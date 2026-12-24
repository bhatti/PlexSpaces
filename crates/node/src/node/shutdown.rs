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

//! Graceful shutdown of a node.
//!
//! The order of the stages matters and is fixed here: health goes NOT_SERVING first so no new
//! work arrives, reminders and the scheduler stop before the applications they feed, applications
//! stop before connections and channels are closed.
//!
//! | Stage | Label | Work |
//! |-------|-------|------|
//! | 0 | `prepare` | refuse new applications, stop the idle monitor, the stale scan and the SWIM probe loop, close the workflow runner (no new executions, no recovery scan) |
//! | 1 | `quiesce` | NOT_SERVING, stop the health evaluator, stop the listener, reminders, scheduler |
//! | 2 | `drain` | wait for the requests counted in flight, at most `grpc_drain_timeout_seconds` |
//! | 3 | `applications` | FIRST abort, join and release the node's workflow runs, then stop the applications, then stop the worker pools (holders get what is left), all within `grace_period_seconds` |
//! | 4 | `teardown` | unregister the node, close channels, log the final state |
//!
//! Design decision: quiesce stops the listener (`signal_server_shutdown` ends the server's
//! accept loop through hyper-util's graceful shutdown) only after NOT_SERVING is published, so a load
//! balancer has seen the node leave before the port closes. Requests already accepted keep
//! running and are waited for by the drain stage through the in-flight counter. The serve future
//! itself is dropped when the whole sequence is over, so the wait for every connection to
//! close (a long-lived stream never does) is bounded by the global timeout; dropping it aborts
//! the connection tasks the accept loop still owns. A signal does not stop the listener by itself: it starts this sequence, and
//! quiesce does the rest. Rejected alternatives: closing the listener on the signal (the port
//! closes before health says NOT_SERVING), and keeping it open until the end (a node that is
//! draining keeps accepting new connections it will then abort).
//!
//! Design decision: quiesce only flips the health status (`enter_shutdown`) and the drain stage
//! alone waits (`drain_requests`), so NOT_SERVING is published once and the wait is not
//! logged as a drain timeout of zero. Rejected alternative: calling `begin_shutdown` twice, the
//! first time with a zero timeout.
//!
//! Design decision: the drain waits for requests counted by the server layer
//! (`in_flight_requests`), which counts a request while its handler runs, so streams are not
//! waited for. It returns as soon as the count is zero; a request that never ends holds it until
//! `min(grpc_drain_timeout_seconds, what is left of the global bound)`, and the stages after it
//! then run anyway. A drain that reaches that cap counts as a timeout of the `drain` stage.
//! Design decision: every stage runs under `timeout_at` of a deadline taken from one
//! [`ShutdownBudget`], so the sequence as a whole ends by `global_timeout_seconds` no matter
//! what hangs. The stages before the teardown (drain, applications) end `TEARDOWN_RESERVE`
//! earlier (see `shutdown_budget.rs`), so a hung application leaves the teardown its time:
//! unregistering and closing the channels still run and the node does not look crashed. When the
//! global bound passes in `prepare` or `quiesce` (stages that cannot be cut short), or in the
//! teardown itself, the node logs one summary, skips the remaining stages and returns an error;
//! work still running is abandoned, never force-killed. The node stays registered then:
//! unregistering is the last stage, after the applications that registered objects under it, and
//! a node that never got there is removed by the heartbeat timeout like a crashed one. Rejected
//! alternative: unregistering first, which would let peers place work on applications that are
//! still stopping.
//!
//! Design decision: the grace period is one budget for all applications, not a timeout each. An
//! application gets the smaller of its own `shutdown_timeout` and what is left of the grace
//! period, so a quick application returns its time to the next one and an application's own
//! limit can only shorten its share. An application not reached when the grace period ends is
//! not stopped and is reported by name. Rejected alternative: a fixed timeout per application,
//! which let N slow applications run N times as long as the node's bound.
//!
//! Design decision: `Node::shutdown` runs once, in a task the node owns. A signal and a
//! programmatic call both end in `shutdown_once`: the first starts the sequence in a spawned
//! task (supervised by a second one, so a panic becomes an `Err` for every caller), and every
//! caller, the first included, only waits on a `watch` channel for the stored result. Dropping a
//! caller (a cancelled gRPC handler, the CLI's timeout) therefore never cancels, repeats or
//! skips a stage. Rejected alternatives: running the sequence as the initializer of a
//! `OnceCell` (the first caller's cancellation dropped the whole sequence in the middle of a
//! stage and the next caller re-ran it from stage 0), and a mutex around the sequence (callers
//! queue behind it and a panic poisons it).

use super::definition::Node;
use super::shutdown_budget::ShutdownBudget;
use plexspaces_actor::list_all_nodes;
use plexspaces_actor::{ApplicationManager as ApplicationManagerTrait, ServiceLocator as _};
use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_application::ApplicationError;
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{timeout_at, Instant};

const STAGE_DURATION_SECONDS: &str = "plexspaces_node_shutdown_stage_duration_seconds";
const STAGE_TIMEOUTS_TOTAL: &str = "plexspaces_node_shutdown_stage_timeouts_total";
const SHUTDOWN_TOTAL: &str = "plexspaces_node_shutdown_total";

/// The stages of a shutdown; the labels are the closed set of the `stage` metric label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Prepare,
    Quiesce,
    Drain,
    Applications,
    Teardown,
}

impl Stage {
    fn label(self) -> &'static str {
        match self {
            Stage::Prepare => "prepare",
            Stage::Quiesce => "quiesce",
            Stage::Drain => "drain",
            Stage::Applications => "applications",
            Stage::Teardown => "teardown",
        }
    }
}

/// Counts a stage that ran out of time: cut off by its deadline, or ended by a limit of its own
/// (the drain cap, an application limit) with work unfinished. A stage that merely finished at
/// its deadline is not a timeout.
fn count_stage_timeout(stage: Stage) {
    metrics::counter!(STAGE_TIMEOUTS_TOTAL, "stage" => stage.label()).increment(1);
}

/// Runs `work` until `deadline` and records how long the stage took. `Err` means the deadline
/// passed and `work` was dropped, which counts as a timeout of the stage.
async fn run_stage<T>(
    stage: Stage,
    deadline: Instant,
    work: impl Future<Output = T>,
) -> Result<T, tokio::time::error::Elapsed> {
    let started = Instant::now();
    let outcome = timeout_at(deadline, work).await;
    let elapsed = started.elapsed();
    metrics::histogram!(STAGE_DURATION_SECONDS, "stage" => stage.label())
        .record(elapsed.as_secs_f64());
    let cut_off = outcome.is_err();
    if cut_off {
        count_stage_timeout(stage);
    }
    tracing::info!(
        stage = stage.label(),
        duration_ms = elapsed.as_millis() as u64,
        cut_off,
        "Shutdown stage finished"
    );
    outcome
}

/// Where the node's one shutdown stands; see the module documentation for why it is a channel
/// value and not a lock or a one-time cell.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum ShutdownState {
    /// No call has started the sequence.
    NotStarted,
    /// The sequence runs in its task.
    Running,
    /// The sequence ended; the error is the text of the failure.
    Done(Result<(), String>),
}

/// Counts logged before, during and after a shutdown.
struct ShutdownSnapshot {
    applications: usize,
    actors: usize,
    mailbox_queue_size: usize,
    messages_routed: usize,
    connected_nodes: usize,
}

/// A running application to stop, in the tenant it is registered under.
struct PlannedStop {
    ctx: RequestContext,
    name: String,
    /// The application's own limit; `None` means what is left of the grace period.
    own_limit: Option<Duration>,
}

/// The application a failed stop is about and whether it exceeded its limit. A stop that
/// cascaded (`StopAborted`) names the application inside the cascade that failed, and a timeout
/// of that application still counts as a timeout of the stage.
fn stop_failure<'a>(error: &'a ApplicationError, planned: &'a str) -> (&'a str, bool) {
    match error {
        ApplicationError::StopAborted {
            application, cause, ..
        } => (application.as_str(), stop_failure(cause, application).1),
        ApplicationError::ShutdownTimeout(_) => (planned, true),
        _ => (planned, false),
    }
}

/// What stopping the applications did so far. Kept outside the stage's future so that a stage
/// cut off by its deadline still reports what it finished.
#[derive(Default)]
struct StopProgress {
    plan: Vec<PlannedStop>,
    /// Index in `plan` of the first stop not finished.
    next: usize,
    stopped: usize,
    /// One `name: error` entry per application that failed or was not stopped.
    failures: Vec<String>,
    /// Applications that exceeded their limit or were never reached.
    unfinished: Vec<String>,
    /// Workflow scopes the runner could not release before the grace deadline (their executions
    /// stay owned until peers find them stale); counts as a timeout of the stage.
    workflow_scopes_unreleased: usize,
}

impl StopProgress {
    /// Marks every planned stop not finished as not stopped: the grace period ended before it
    /// started, or while it ran and the stage was cut off.
    fn abandon_unreached(&mut self) {
        for planned in &self.plan[self.next..] {
            tracing::warn!(
                application = %planned.name,
                tenant_id = %planned.ctx.tenant_id,
                "Application not stopped: the grace period ended"
            );
            self.unfinished.push(planned.name.clone());
            self.failures.push(format!(
                "{}: not stopped, the grace period ended",
                planned.name
            ));
        }
        self.next = self.plan.len();
    }
}

/// Time the stage reserves for the forced stop of the pools: the holders' wait ends this long
/// before the grace deadline, because the stage is cut off at the deadline and a force-stop that
/// starts after it would never finish (workers would outlive the node).
const POOL_FORCE_STOP_RESERVE: Duration = Duration::from_secs(2);

/// How long the pool holders may keep their checkouts, given the grace time left.
fn pool_holder_wait(left: Duration) -> Duration {
    left.saturating_sub(POOL_FORCE_STOP_RESERVE)
}

impl Node {
    /// Gracefully shuts the node and all its applications down.
    ///
    /// Runs the shutdown stages (see the module documentation): stop accepting work, stop
    /// background tasks, drain in-flight requests, stop the applications within the grace
    /// period, unregister this node (and only this node) from the node registry, close channels.
    ///
    /// `timeout` is the hard bound of the whole shutdown. It replaces the release config's
    /// `global_timeout_seconds`, and the configured grace period and drain cap are lowered to it
    /// when they exceed it.
    ///
    /// Only the first call runs the sequence; concurrent and later calls wait for it and return
    /// its result.
    ///
    /// # Errors
    /// `ApplicationError` when an application failed to stop or the bound expired; the error
    /// names the stage and the applications that did not finish.
    ///
    /// # Signal handling
    /// SIGTERM/SIGINT end in the same sequence with the limits of the release config. See
    /// `start()` for the signal handler registration.
    ///
    /// ## Example
    /// ```ignore
    /// // Graceful shutdown that must be over in 30 seconds
    /// node.shutdown(tokio::time::Duration::from_secs(30)).await?;
    /// ```
    pub async fn shutdown(&self, timeout: Duration) -> Result<(), ApplicationError> {
        self.shutdown_once(Some(timeout)).await
    }

    /// The shutdown a signal starts: the limits come from the release config.
    pub(super) async fn shutdown_with_configured_limits(&self) -> Result<(), ApplicationError> {
        self.shutdown_once(None).await
    }

    /// Starts the shutdown sequence if no call has, then waits for its stored result.
    ///
    /// Cancel-safe: the sequence runs in a task the node owns, so dropping this future (for
    /// any caller, the first included) stops only the waiting.
    async fn shutdown_once(&self, timeout: Option<Duration>) -> Result<(), ApplicationError> {
        self.start_shutdown(timeout);
        self.wait_until_shut_down().await
    }

    /// Starts the sequence if no call has and returns whether this call did; never waits.
    ///
    /// `send_if_modified` decides under the channel's own lock, so exactly one caller sees
    /// `NotStarted`; no lock is held across an await. A later call costs one lock round trip and
    /// no allocation.
    pub(super) fn start_shutdown(&self, timeout: Option<Duration>) -> bool {
        let first = self.shutdown_state.send_if_modified(|state| {
            let first = *state == ShutdownState::NotStarted;
            if first {
                *state = ShutdownState::Running;
            }
            first
        });
        if first {
            tokio::spawn(self.clone().supervise_shutdown(timeout));
        }
        first
    }

    /// Waits for the result of the node's shutdown, which some other call started or will start.
    pub(super) async fn wait_until_shut_down(&self) -> Result<(), ApplicationError> {
        let mut state = self.shutdown_state.subscribe();
        let finished = state
            .wait_for(|state| matches!(state, ShutdownState::Done(_)))
            .await
            .map_err(|_| ApplicationError::Other("The shutdown state was dropped".to_string()))?;
        match &*finished {
            ShutdownState::Done(result) => result.clone().map_err(ApplicationError::Other),
            _ => Err(ApplicationError::Other(
                "The shutdown has not finished".to_string(),
            )),
        }
    }

    /// Runs the sequence in a task of its own and stores how it ended. A panic or a cancellation
    /// of that task is stored as an error, so the waiting callers are never left hanging.
    async fn supervise_shutdown(self, timeout: Option<Duration>) {
        let runner = self.clone();
        let sequence = tokio::spawn(async move {
            let config = runner
                .release_spec
                .read()
                .await
                .as_ref()
                .and_then(|spec| spec.shutdown.clone());
            runner
                .run_shutdown(ShutdownBudget::start(config.as_ref(), timeout))
                .await
        });
        let result = sequence
            .await
            .unwrap_or_else(|error| Err(format!("The shutdown task failed: {error}")));
        self.shutdown_state
            .send_replace(ShutdownState::Done(result));
    }

    /// The hard bound of a shutdown that a signal starts: the release config's
    /// `global_timeout_seconds` after normalization (the default for no config).
    ///
    /// A process that hosts the node uses it to bound how long it waits for the node to finish.
    pub async fn configured_shutdown_timeout(&self) -> Duration {
        let config = self
            .release_spec
            .read()
            .await
            .as_ref()
            .and_then(|spec| spec.shutdown.clone());
        Duration::from_secs(
            super::shutdown_budget::effective_limits(config.as_ref()).global_timeout_seconds,
        )
    }

    /// The grace period applications get to stop (`grace_period_seconds` after normalization, the
    /// default for no config). The application service takes it at build as its undeploy fallback.
    pub async fn configured_shutdown_grace(&self) -> Duration {
        let config = self
            .release_spec
            .read()
            .await
            .as_ref()
            .and_then(|spec| spec.shutdown.clone());
        Duration::from_secs(
            super::shutdown_budget::effective_limits(config.as_ref()).grace_period_seconds,
        )
    }

    /// The result of the node's shutdown once it has finished: `None` while it has not run or is
    /// still running, `Some(Err(text))` when it failed or hit the global bound.
    pub fn shutdown_result(&self) -> Option<Result<(), String>> {
        match &*self.shutdown_state.borrow() {
            ShutdownState::Done(result) => Some(result.clone()),
            ShutdownState::NotStarted | ShutdownState::Running => None,
        }
    }

    /// Logs the release settings that make a shutdown likely to abandon applications.
    pub(super) async fn warn_on_risky_shutdown_limits(&self) {
        let spec = self.release_spec.read().await;
        for warning in super::shutdown_budget::limit_warnings(spec.as_ref()) {
            tracing::warn!(node_id = %self.id.as_str(), warning = %warning, "Risky shutdown settings");
        }
    }

    async fn run_shutdown(&self, budget: ShutdownBudget) -> Result<(), String> {
        tracing::warn!(
            node_id = %self.id.as_str(),
            global = ?budget.global(),
            grace = ?budget.grace,
            drain = ?budget.drain,
            "Starting graceful shutdown"
        );
        let Ok(initial) =
            run_stage(Stage::Prepare, budget.deadline(), self.prepare_shutdown()).await
        else {
            return Err(self.abandon_shutdown(&budget, Stage::Prepare, None));
        };
        tracing::warn!(
            node_id = %self.id.as_str(),
            applications = initial.applications,
            actors = initial.actors,
            mailbox_queue_size = initial.mailbox_queue_size,
            messages_routed = initial.messages_routed,
            connected_nodes = initial.connected_nodes,
            "Shutdown initial state"
        );

        if run_stage(Stage::Quiesce, budget.deadline(), self.quiesce())
            .await
            .is_err()
        {
            return Err(self.abandon_shutdown(&budget, Stage::Quiesce, None));
        }
        self.drain_stage(&budget).await?;
        let progress = self.applications_stage(&budget).await;
        // Only a zero bound or a clock jump gets here: the stages before the teardown end by the
        // teardown reserve. Nothing is left to unregister or close with: the sequence ends here.
        if budget.is_exhausted() {
            return Err(self.abandon_shutdown(&budget, Stage::Applications, Some(&progress)));
        }
        self.teardown_stage(&budget, &initial, progress).await
    }

    /// Stage 2. Reaching the drain cap is not a failure (the stragglers are cut off by the next
    /// stages); only an exhausted global bound ends the sequence.
    async fn drain_stage(&self, budget: &ShutdownBudget) -> Result<(), String> {
        let drain_limit = budget.drain.min(budget.remaining());
        let drained = run_stage(
            Stage::Drain,
            budget.stage(budget.drain),
            self.drain_in_flight_requests(drain_limit),
        )
        .await;
        match drained {
            Ok(false) => count_stage_timeout(Stage::Drain),
            Err(_) if budget.is_exhausted() => {
                return Err(self.abandon_shutdown(budget, Stage::Drain, None))
            }
            Ok(true) | Err(_) => {}
        }
        Ok(())
    }

    /// Stage 3: what the grace period let the applications do, including the ones it cut off.
    async fn applications_stage(&self, budget: &ShutdownBudget) -> StopProgress {
        let grace_deadline = budget.stage(budget.grace);
        let mut progress = StopProgress::default();
        let started = Instant::now();
        let cut_off = run_stage(Stage::Applications, grace_deadline, async {
            self.stop_applications(grace_deadline, &mut progress).await;
            self.stop_pools(grace_deadline).await;
        })
        .await
        .is_err();
        if cut_off {
            progress.abandon_unreached();
        } else if !progress.unfinished.is_empty() || progress.workflow_scopes_unreleased > 0 {
            // Not cut off, but an application used up its limit, the grace period ended before
            // the rest were reached, or the workflow runner ran out of time releasing scopes.
            count_stage_timeout(Stage::Applications);
        }
        tracing::info!(
            applications_stopped = progress.stopped,
            failures = progress.failures.len(),
            duration = ?started.elapsed(),
            "Applications stopped"
        );
        progress
    }

    /// Stage 4, the only one that may use the teardown reserve: ends the sequence with the
    /// outcome of the applications stage.
    async fn teardown_stage(
        &self,
        budget: &ShutdownBudget,
        initial: &ShutdownSnapshot,
        progress: StopProgress,
    ) -> Result<(), String> {
        let teardown = run_stage(Stage::Teardown, budget.deadline(), async {
            self.unregister_local_node().await;
            self.close_channels().await;
            self.service_locator.shutdown_metrics_upkeep().await;
            self.log_final_state(initial, progress.stopped).await;
        })
        .await;
        if teardown.is_err() {
            return Err(self.abandon_shutdown(budget, Stage::Teardown, Some(&progress)));
        }

        metrics::counter!(SHUTDOWN_TOTAL, "result" => "completed").increment(1);
        if progress.failures.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "Failed to stop applications: {}",
                progress.failures.join(", ")
            ))
        }
    }

    /// Ends a shutdown whose global bound passed in `stage`: one summary, no further stages.
    /// Returns the error text of the shutdown.
    fn abandon_shutdown(
        &self,
        budget: &ShutdownBudget,
        stage: Stage,
        progress: Option<&StopProgress>,
    ) -> String {
        let unfinished = progress.map_or(&[][..], |progress| &progress.unfinished[..]);
        tracing::error!(
            node_id = %self.id.as_str(),
            stage = stage.label(),
            budget_ms = budget.global().as_millis() as u64,
            elapsed_ms = budget.elapsed().as_millis() as u64,
            unfinished_applications = ?unfinished,
            "Shutdown exceeded the global timeout; the remaining stages were skipped"
        );
        metrics::counter!(SHUTDOWN_TOTAL, "result" => "forced").increment(1);
        format!(
            "Shutdown exceeded the global timeout of {}s during stage '{}'; applications not stopped: [{}]",
            budget.global().as_secs(),
            stage.label(),
            unfinished.join(", ")
        )
    }

    /// Stage 0: no application may start, and no background pass may race the applications
    /// being stopped. Returns the counts logged for comparison at the end.
    async fn prepare_shutdown(&self) -> ShutdownSnapshot {
        self.application_manager.request_shutdown().await;
        self.stop_idle_timeout_monitor().await;
        self.stop_stale_node_scan().await;
        self.stop_blob_reaper().await;
        self.stop_gateway().await;
        self.stop_swim_probing().await;
        // New workflow executions are refused and the recovery scan stops; the runs themselves
        // are stopped and released first thing in the applications stage
        self.close_workflow_runner().await;
        self.collect_shutdown_metrics().await
    }

    /// Stage 1: stop work from arriving and the tasks that feed applications.
    async fn quiesce(&self) {
        self.enter_health_shutdown().await;
        // After the final NOT_SERVING is published: the cache stays fresh during the drain.
        self.stop_health_evaluator().await;
        self.signal_server_shutdown().await;

        // Stop reminder delivery before the actors it delivers to are stopped.
        self.service_locator.shutdown_reminder_service().await;
        self.stop_background_scheduler().await;
    }

    /// Sets the health reporter NOT_SERVING. The reporter's shutdown hook sets the
    /// ServiceLocator shutdown flag.
    async fn enter_health_shutdown(&self) {
        let health_reporter_guard = self.health_reporter.read().await;
        if let Some(ref health_reporter) = *health_reporter_guard {
            health_reporter.enter_shutdown().await;
            tracing::debug!("Health set to NOT_SERVING");
        } else {
            // Fallback: if health reporter not available, set ServiceLocator flag directly
            self.service_locator.request_shutdown();
            tracing::debug!("ServiceLocator shutdown flag set (health reporter not available)");
        }
    }

    /// Stage 2: waits up to `limit` for the requests the server layer counts as in flight.
    /// Returns whether none were left.
    async fn drain_in_flight_requests(&self, limit: Duration) -> bool {
        let health_reporter = self.health_reporter.read().await.clone();
        match health_reporter {
            Some(health_reporter) => health_reporter.drain_requests(limit).await.2,
            // Without a reporter nothing counts requests.
            None => true,
        }
    }

    /// Stops the listener if the node is serving: the server stops accepting connections and
    /// lets the ones it has finish (see the module documentation). It does not end the serve
    /// future; that ends with the sequence. Works for a programmatic `shutdown` as for a signal.
    async fn signal_server_shutdown(&self) {
        let mut shutdown_tx = self.shutdown_tx.write().await;
        if let Some(tx) = shutdown_tx.take() {
            // A send error means the server already stopped.
            let _ = tx.send(());
            tracing::debug!("Listener stop signal sent");
        }
    }

    /// Stop background scheduler
    async fn stop_background_scheduler(&self) {
        let scheduler = self.background_scheduler.read().await;
        if let Some(scheduler) = scheduler.as_ref() {
            scheduler.stop();
            // The quiesce stage runs under the global shutdown deadline, which bounds this wait;
            // the request in flight is written before the stores close.
            scheduler.wait_stopped().await;
            tracing::debug!("Background scheduler stopped");
        }
    }

    /// Stage 3: stops the applications of the release in reverse order when a ReleaseSpec lists
    /// any, then every other running application. Embedded/test nodes may carry a runtime-only
    /// ReleaseSpec (for example to select in-memory backends) without listing applications, and
    /// applications may be registered directly with the ApplicationManager; those are stopped
    /// last registered first.
    ///
    /// Design decision: the applications the release does not list are planned by name from the
    /// manager's running keys, like the listed ones, so each gets the smaller of its limit
    /// (none: the rest of the grace period) and what is left, and an application the grace
    /// period ends before is named in the failure. Rejected alternative: one `stop_running` call
    /// for them, which gave every application the same duration and could report a cut-off pass
    /// only as a whole.
    ///
    /// Design decision: the plan above (release in reverse, then the others newest first) is
    /// the preference; the manager then moves every application behind the applications that
    /// depend on it (`ApplicationSpec.dependencies`). Every running application is in the plan,
    /// so each dependent is normally its own step with its own limit, named if the grace period
    /// ends before it. The manager's `stop` also cascades to running dependents, as a safety
    /// net for one that started after the plan was built or is still starting: it is stopped
    /// inside the step of the application it depends on, under that step's limit. A timeout of
    /// such a dependent is still a stage timeout and the dependent is named (`stop_failure`).
    /// Rejected alternative: relying on the cascade alone, which would charge every dependent to
    /// the limit of the application that triggered it.
    ///
    /// The stop of an application is bounded by its limit, so the loop ends by the deadline on
    /// its own; the stage's `timeout_at` only backstops what does not time out.
    async fn stop_applications(&self, grace_deadline: Instant, progress: &mut StopProgress) {
        // First: the workflow runs the node owns are aborted, joined and released, so that peers
        // take the executions over at once while the applications (which may start workflow
        // executions while they stop) are still there
        if let Some(report) = self.stop_workflow_runner(grace_deadline).await {
            progress.workflow_scopes_unreleased = report.unreleased_scopes.len();
        }
        // Starts in flight were cancelled by the shutdown request of stage 0; wait (within the
        // grace period) for their cleanup and rollback so what they left running is in the plan.
        let grace_left = grace_deadline.saturating_duration_since(Instant::now());
        if !self.application_manager.wait_for_batches(grace_left).await {
            tracing::warn!("Application starts or stops were still running when the grace period began to run out");
        }
        progress.plan = self.release_stop_plan().await;
        self.add_unlisted_applications(&mut progress.plan).await;
        self.order_plan_by_dependencies(&mut progress.plan).await;
        while progress.next < progress.plan.len() {
            let remaining = grace_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                progress.abandon_unreached();
                return;
            }
            let planned = &progress.plan[progress.next];
            let (ctx, name) = (planned.ctx.clone(), planned.name.clone());
            let limit = planned
                .own_limit
                .map_or(remaining, |own| own.min(remaining));

            match self.application_manager.stop(&ctx, &name, limit).await {
                Ok(stopped) => progress.stopped += stopped.len(),
                Err(e) => {
                    tracing::warn!(
                        application = %name,
                        tenant_id = %ctx.tenant_id,
                        error = %e,
                        "Failed to stop application during shutdown (continuing with others)"
                    );
                    let (failed, timed_out) = stop_failure(&e, &name);
                    if timed_out {
                        progress.unfinished.push(failed.to_string());
                    }
                    progress.failures.push(format!("{}: {}", failed, e));
                }
            }
            progress.next += 1;
        }
    }

    /// Stops the worker pools after the applications, which may hold checkouts and return them
    /// while they stop; holders still out when the grace period ends are cut off.
    async fn stop_pools(&self, grace_deadline: Instant) {
        // Before the pools: a running task holds one of their workers.
        self.stop_tasks(grace_deadline.saturating_duration_since(Instant::now()))
            .await;
        if let Some(pools) = self.service_locator.get_elastic_pool_service().await {
            let left = grace_deadline.saturating_duration_since(Instant::now());
            pools.shutdown(pool_holder_wait(left)).await;
        }
        // After the pools: their holders may enqueue while they stop. Before the channels close.
        self.stop_outbox(grace_deadline.saturating_duration_since(Instant::now()))
            .await;
    }

    /// The enabled, running applications of the release in reverse order, each in the tenant its
    /// spec names.
    async fn release_stop_plan(&self) -> Vec<PlannedStop> {
        let release_spec = self.release_spec.read().await;
        let Some(spec) = release_spec.as_ref() else {
            return Vec::new();
        };
        // Reverse release order is the preference; `order_plan_by_dependencies` makes it correct.
        let mut plan = Vec::new();
        for app_config in spec.applications.iter().rev() {
            if !app_config.enabled {
                continue;
            }
            let Some(ctx) = self.release_application_context(app_config).await else {
                continue;
            };
            let app_state = ApplicationManagerTrait::get_state(
                self.application_manager.as_ref(),
                &ctx,
                &app_config.name,
            )
            .await;
            if app_state
                != Some(
                    plexspaces_proto::v1::application::ApplicationState::ApplicationStateRunning,
                )
            {
                continue;
            }
            let own_limit = self.declared_stop_limit(&ctx, &app_config.name).await;
            plan.push(PlannedStop {
                ctx,
                name: app_config.name.clone(),
                own_limit,
            });
        }
        plan
    }

    /// The stop limit the application declared at registration, the same one an undeploy uses:
    /// release-listed and API-deployed applications alike. Decision: the manager owns the value,
    /// so node shutdown and undeploy cannot disagree. Rejected: reading the release spec, which
    /// does not list applications deployed through the API.
    async fn declared_stop_limit(&self, ctx: &RequestContext, name: &str) -> Option<Duration> {
        self.application_manager
            .declared_shutdown_timeout(ctx, name)
            .await
    }

    /// Appends the running applications the plan does not contain, newest first, each with the
    /// limit it declared (if any), in the tenant that registered it.
    async fn add_unlisted_applications(&self, plan: &mut Vec<PlannedStop>) {
        for (tenant_id, name) in self.application_manager.running_application_keys().await {
            if plan
                .iter()
                .any(|planned| planned.ctx.tenant_id == tenant_id && planned.name == name)
            {
                continue;
            }
            // tenant-source: the tenant the application registered under; an application id
            // is a namespace (`application_service/context.rs`), so the name is the
            // namespace. Shutdown serves no request.
            let ctx = RequestContext::new_without_auth(tenant_id, name.clone());
            let own_limit = self.declared_stop_limit(&ctx, &name).await;
            plan.push(PlannedStop {
                ctx,
                name,
                own_limit,
            });
        }
    }

    /// Reorders `plan` so no application is stopped before an application that depends on it;
    /// the order among applications without such a relation is kept.
    async fn order_plan_by_dependencies(&self, plan: &mut Vec<PlannedStop>) {
        let keys: Vec<(String, String)> = plan
            .iter()
            .map(|planned| (planned.ctx.tenant_id.clone(), planned.name.clone()))
            .collect();
        let ordered = self.application_manager.order_for_stop(&keys).await;
        let mut by_key: HashMap<(String, String), PlannedStop> =
            keys.into_iter().zip(plan.drain(..)).collect();
        plan.extend(ordered.iter().filter_map(|key| by_key.remove(key)));
    }

    /// Removes this node, and only this node, from the node registry. Other nodes share the
    /// registry; unregistering them would mark their objects dead and delete their registrations.
    async fn unregister_local_node(&self) {
        let service_locator_trait: Arc<dyn plexspaces_actor::ServiceLocator> =
            self.service_locator().clone() as Arc<dyn plexspaces_actor::ServiceLocator>;
        let Some(node_registry) = service_locator_trait.get_node_registry().await else {
            return;
        };
        let ctx = service_locator_trait
            .request_context_for_system_operations()
            .await;
        if let Err(e) = node_registry.unregister_node(&ctx, self.id.as_str()).await {
            tracing::warn!(
                node_id = %self.id.as_str(),
                error = %e,
                "Failed to unregister the node during shutdown"
            );
        }
    }

    /// No application can use a channel any more: close every tenant's channels, and the
    /// scheduler's shard-group queues, which the router can no longer serve.
    async fn close_channels(&self) {
        if let Some(channel_service) = self.service_locator.get_channel_service().await {
            channel_service.shutdown().await;
        }
        plexspaces_service_traits::ChannelService::shutdown(&*self.scheduler_channels).await;
    }

    async fn log_final_state(&self, initial: &ShutdownSnapshot, apps_stopped: usize) {
        if !tracing::enabled!(tracing::Level::INFO) {
            return;
        }
        let last = self.collect_shutdown_metrics().await;
        tracing::info!(
            node_id = %self.id.as_str(),
            applications = last.applications,
            applications_stopped = apps_stopped,
            actors = last.actors,
            actors_stopped = initial.actors.saturating_sub(last.actors),
            messages_routed = last.messages_routed,
            messages_routed_during_shutdown = last.messages_routed.saturating_sub(initial.messages_routed),
            "Shutdown final state"
        );
    }

    /// Collect shutdown metrics for logging
    async fn collect_shutdown_metrics(&self) -> ShutdownSnapshot {
        // Get application count
        let application_count = self.application_manager.application_count().await;

        // Get actor count and mailbox queue sizes
        let (actor_count, total_mailbox_queue_size) =
            if let Some(actor_registry) = self.service_locator.actor_registry().await {
                let live_actor_entries = actor_registry.live_actor_entries().await;
                let actor_count = live_actor_entries.len();

                // `MessageSender` does not expose mailbox depth, so only the actor count is known.
                (actor_count, 0)
            } else {
                (0, 0)
            };

        // Get active requests (from node metrics)
        let node_metrics = self.metrics().await;
        let active_requests = node_metrics.messages_routed as usize;

        // Get connected nodes from NodeRegistry
        let service_locator_trait: Arc<dyn plexspaces_actor::ServiceLocator> =
            self.service_locator().clone() as Arc<dyn plexspaces_actor::ServiceLocator>;
        let connected_nodes =
            if let Some(node_registry) = service_locator_trait.get_node_registry().await {
                let ctx = service_locator_trait
                    .request_context_for_system_operations()
                    .await;
                match list_all_nodes(node_registry.as_ref(), &ctx, None).await {
                    Ok(nodes) => nodes.len(),
                    Err(_) => 0,
                }
            } else {
                0
            };

        ShutdownSnapshot {
            applications: application_count,
            actors: actor_count,
            mailbox_queue_size: total_mailbox_queue_size,
            messages_routed: active_requests,
            connected_nodes,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_actor::test_metrics::{counter_sum, counter_totals_async};

    #[test]
    fn pool_holders_wait_leaves_the_force_stop_reserve_and_never_underflows() {
        let reserve = POOL_FORCE_STOP_RESERVE;
        assert_eq!(
            pool_holder_wait(Duration::from_secs(30)),
            Duration::from_secs(30) - reserve
        );
        assert_eq!(pool_holder_wait(reserve), Duration::ZERO);
        assert_eq!(pool_holder_wait(Duration::ZERO), Duration::ZERO);
    }

    fn stage_timeouts(stage: Stage, deadline_after: Duration, work_takes: Option<Duration>) -> u64 {
        let totals = counter_totals_async(async move {
            tokio::time::pause();
            let deadline = Instant::now() + deadline_after;
            let work = async move {
                match work_takes {
                    Some(takes) => tokio::time::sleep(takes).await,
                    None => std::future::pending().await,
                }
            };
            let _ = run_stage(stage, deadline, work).await;
        });
        counter_sum(&totals, STAGE_TIMEOUTS_TOTAL, "stage", stage.label())
    }

    #[test]
    fn a_stage_counts_a_timeout_only_when_the_deadline_cut_it_off() {
        let limit = Duration::from_secs(5);
        assert_eq!(
            stage_timeouts(Stage::Prepare, limit, Some(Duration::from_secs(1))),
            0
        );
        assert_eq!(
            stage_timeouts(Stage::Prepare, limit, Some(limit)),
            0,
            "work that finishes exactly at the deadline was not cut off"
        );
        assert_eq!(stage_timeouts(Stage::Prepare, limit, None), 1);
    }

    #[test]
    fn a_cascaded_timeout_is_a_timeout_of_the_dependent_that_exceeded_its_limit() {
        let timeout = ApplicationError::ShutdownTimeout(prost_types::Duration {
            seconds: 5,
            nanos: 0,
        });
        assert_eq!(stop_failure(&timeout, "planned"), ("planned", true));

        let refused = ApplicationError::ShutdownFailed("refused".to_string());
        assert_eq!(stop_failure(&refused, "planned"), ("planned", false));

        let cascaded = ApplicationError::StopAborted {
            application: "dependent".to_string(),
            cause: Box::new(ApplicationError::ShutdownTimeout(prost_types::Duration {
                seconds: 5,
                nanos: 0,
            })),
            stopped: vec![],
        };
        assert_eq!(stop_failure(&cascaded, "planned"), ("dependent", true));

        let cascaded_failure = ApplicationError::StopAborted {
            application: "dependent".to_string(),
            cause: Box::new(refused),
            stopped: vec![],
        };
        assert_eq!(
            stop_failure(&cascaded_failure, "planned"),
            ("dependent", false)
        );
    }

    /// An application that only declares dependencies.
    struct DependentApp {
        name: String,
        dependencies: Vec<String>,
    }

    #[async_trait::async_trait]
    impl plexspaces_application::Application for DependentApp {
        fn name(&self) -> &str {
            &self.name
        }
        fn version(&self) -> &str {
            "0.1.0"
        }
        fn settings(&self) -> plexspaces_application::ApplicationSettings<'_> {
            plexspaces_application::ApplicationSettings {
                dependencies: &self.dependencies,
                start_timeout: None,
                shutdown_timeout: None,
                restart_policy: None,
            }
        }
        async fn start(
            &mut self,
            _node: Arc<dyn plexspaces_application::ApplicationNode>,
        ) -> Result<(), ApplicationError> {
            Ok(())
        }
        async fn stop(&mut self, _limit: Duration) -> Result<(), ApplicationError> {
            Ok(())
        }
    }

    fn planned(tenant: &str, name: &str, own_limit: Option<Duration>) -> PlannedStop {
        PlannedStop {
            ctx: RequestContext::new_without_auth(tenant.to_string(), name.to_string()),
            name: name.to_string(),
            own_limit,
        }
    }

    #[tokio::test]
    async fn the_plan_is_reordered_behind_dependents_and_keeps_limits_and_other_order() {
        let node = Arc::new(Node::new(
            super::super::NodeId::new("order-node"),
            super::super::default_node_config(),
        ));
        let manager = node.application_manager();
        manager
            .set_node_context(node.clone() as Arc<dyn plexspaces_application::ApplicationNode>)
            .await;
        for (name, deps) in [("web", &["db"][..]), ("db", &[][..]), ("batch", &[][..])] {
            let app = DependentApp {
                name: name.to_string(),
                dependencies: deps.iter().map(|d| d.to_string()).collect(),
            };
            let ctx = RequestContext::new_without_auth("t".to_string(), name.to_string());
            manager.register(&ctx, Box::new(app)).await.unwrap();
        }
        let ctx = RequestContext::new_without_auth("t".to_string(), "web".to_string());
        manager.start(&ctx, "web").await.unwrap();
        manager.start(&ctx, "batch").await.unwrap();
        // The preference puts the dependency first, with a limit; "batch" is unrelated. The
        // walk from "db" first emits what depends on it, then "db"; "batch" keeps its turn.
        let mut plan = vec![
            planned("t", "db", Some(Duration::from_secs(7))),
            planned("t", "batch", None),
            planned("t", "web", None),
        ];

        node.order_plan_by_dependencies(&mut plan).await;

        let names: Vec<&str> = plan.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["web", "db", "batch"]);
        let db = plan.iter().find(|p| p.name == "db").unwrap();
        assert_eq!(db.own_limit, Some(Duration::from_secs(7)));
    }
}
