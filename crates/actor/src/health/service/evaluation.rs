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

//! Dependency evaluation: a shared cache of the readiness checkers' results, the status channel
//! that `Watch` streams follow, and the background evaluator loop.
//!
//! ## Design decisions
//! - **Read-through cache, not an evaluator-owned result.** Probes read the cached dependency
//!   results and re-run the checkers themselves when the cache is older than twice the
//!   evaluation interval; the evaluator only keeps the cache fresh (max age 0). Correctness
//!   therefore never depends on the evaluator task being alive: if it dies or stalls, probes
//!   heal the cache, and a reporter without an evaluator (tests, embedded use) still
//!   works. Rejected: probes that only read what the evaluator published (stale forever when
//!   the evaluator stops, and unusable without one).
//! - **Single flight in a detached task.** The checkers run in one task that the reporter
//!   owns, and every caller (probe, evaluator, startup) awaits that run's shared result. A
//!   caller that is cancelled (a probe whose client went away) therefore never discards the
//!   run: the cache is still filled and the statuses are still published. N concurrent probes
//!   cause one run of the checkers; `Check` is unauthenticated, so without the cache every
//!   call would run live dependency I/O. The task is aborted when the reporter is dropped. Rejected:
//!   the first caller runs the checkers inline while the others wait on a lock (cancelling the
//!   first caller loses the work and the publish).
//! - **Bounded, contained checkers.** All checkers run concurrently, each in a child task, so a
//!   panicking one is reported as an unhealthy dependency instead of unwinding through the
//!   probe or the evaluator. The context's timeout (5 s by default) is enforced by the checker
//!   wrapper when there is one (the node's circuit breaker, which must see the timeout as a
//!   failure, see `check_within_timeout`); the evaluator adds a backstop one second later for
//!   checkers that are not wrapped, so a hung dependency can never hang a probe. The grace is
//!   what lets the wrapper's own timeout win. Rejected: a single outer timeout (it drops the
//!   wrapper before it can record the failure, so a hung dependency would never open its
//!   circuit).
//! - **The channel carries statuses only.** [`HealthSnapshot`] holds the overall status, the
//!   per-service statuses and the node flags, never reasons (those stay on the probe path), so
//!   equal snapshots are really equal and `send_if_modified` wakes watchers only on a change.
//!   Rejected: per-watcher polling (cost grows with watchers and polls re-run the rule).
//! - **Publishes are serialised.** A snapshot is computed from several locks, so two
//!   concurrent publishes could apply out of order and let a stale `SERVING` overwrite the
//!   `NOT_SERVING` of a shutdown; `publish_lock` makes compute-and-send atomic. The lock is
//!   private to this module (owner-approved): callers cannot hold it across other awaits, so
//!   it cannot join a lock cycle.
//! - **Registering a checker bumps a generation, it does not wait.** A run that started before
//!   the registration neither fills the cache (its results lack the new checker) nor is joined
//!   by later callers; the cache is cleared and the statuses are published, so the node is
//!   `NOT_SERVING` until the next refresh has seen the new checker. Registration does not wake
//!   the evaluator: the node registers every checker before it starts the evaluator, and a
//!   late one is picked up by the next run or by the first probe. Rejected: serialising
//!   registration behind a run in flight (it could block for the checker timeout behind a
//!   hung dependency).
//! - **SERVING only after the dependencies were seen.** `mark_startup_complete` awaits a
//!   refresh first, and a reporter with readiness checkers and an empty cache (just
//!   registered) publishes `NOT_SERVING` until the next refresh.
//! - **Shutdown wins.** Once shutdown began, nothing publishes `SERVING` again, see
//!   `lifecycle`.
//! - **Jittered sleep after each run, not a fixed-period interval.** The delay is the
//!   interval +-10% so nodes started together do not probe their dependencies in lockstep. A
//!   run that overruns the delay is followed by a full delay (never a catch-up burst), which
//!   is the `Delay` missed-tick behaviour; `tokio::time::interval` cannot jitter its period.
//! - **Counters.** Each evaluator run counts one liveness and one readiness probe with
//!   `source="background"`; external probes count with `source="probe"`; publishes,
//!   `is_ready` and read-through refreshes count nothing, so the series show probe pressure
//!   and evaluator cadence separately.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::SystemTime;

use plexspaces_proto::system::v1::{
    DependencyCheck, HealthProbeConfig, HealthStatus, NodeHealthState, ServingStatus,
};
use rand::Rng;
use tokio::sync::{watch, Mutex, RwLock};
use tokio::task::JoinSet;
use tokio::time::{Duration, Instant};

use super::checks::{dependency_failures, record_probe, Probe, Source};
use super::in_flight::InFlightRequests;
use super::reporter::PlexSpacesHealthReporter;
use crate::health_checker::{run_health_check, HealthCheckContext, HealthChecker};

/// Evaluation interval when the probe config leaves `monitoring_interval` unset or zero.
const DEFAULT_EVALUATION_INTERVAL: Duration = Duration::from_secs(5);

/// Bounds of the evaluation interval: shorter would hammer dependencies, longer would leave
/// probes mostly on the read-through path.
const MIN_EVALUATION_INTERVAL: Duration = Duration::from_secs(1);
const MAX_EVALUATION_INTERVAL: Duration = Duration::from_secs(60);

/// Fraction of the interval by which each delay is randomly shortened or lengthened.
const JITTER_FRACTION: f64 = 0.1;

/// How long after the context's timeout the evaluator gives up on a checker that does not
/// enforce the timeout itself; see the module docs.
const BACKSTOP_GRACE: Duration = Duration::from_secs(1);

/// Times a caller starts or joins a run again when the run it awaited was cancelled (replaced
/// by a newer generation) before it finished.
const REFRESH_ATTEMPTS: usize = 2;

/// Error text of a dependency whose evaluation task did not complete (it panicked).
const EVALUATION_FAILED: &str = "dependency evaluation failed";

/// Queue depth threshold used when the probe config does not set one.
const DEFAULT_QUEUE_DEPTH_THRESHOLD: u64 = 10_000;

/// `grpc.health.v1` service name of the liveness probe: alive and not shutting down, with no
/// view of the dependencies.
pub(super) const LIVENESS_PROBE: &str = "liveness";
/// Service name of the readiness probe: alive and ready through the cached dependency view,
/// the same rule as the overall (empty) name.
pub(super) const READINESS_PROBE: &str = "readiness";
/// Service name of the startup probe: startup complete.
pub(super) const STARTUP_PROBE: &str = "startup";

/// The statuses that `grpc.health.v1` `Watch` streams follow.
///
/// Carries statuses only (no reasons), so two equal snapshots mean nothing a watcher can see
/// has changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HealthSnapshot {
    /// Status of the whole node: `NOT_SERVING` unless alive, ready and not shutting down.
    pub overall: ServingStatus,
    /// Status of each service the reporter tracks.
    pub services: HashMap<String, ServingStatus>,
    /// Whether the node is alive (the liveness probe also requires no shutdown).
    pub alive: bool,
    /// Whether startup has completed (the startup probe also requires no shutdown).
    pub startup_complete: bool,
    /// Set once graceful shutdown has begun; a watcher ends its stream after sending
    /// `NOT_SERVING`.
    pub shutting_down: bool,
}

impl HealthSnapshot {
    /// The state of a reporter that has not completed startup.
    fn initial() -> Self {
        Self {
            overall: ServingStatus::ServingStatusNotServing,
            services: HashMap::new(),
            alive: true,
            startup_complete: false,
            shutting_down: false,
        }
    }

    /// The status a `Check` or `Watch` of `name` reports. The only place the names map to
    /// rules: the empty name and `readiness` are the overall status, `liveness` and `startup`
    /// follow the node's own flags (all three are `NOT_SERVING` once shutdown began), any
    /// other name is that service's own status, `UNKNOWN` when the reporter does not track
    /// it. The probe names shadow a service registered under the same name.
    pub fn status_of(&self, name: &str) -> ServingStatus {
        let serving_unless_shutdown = |up: bool| {
            if up && !self.shutting_down {
                ServingStatus::ServingStatusServing
            } else {
                ServingStatus::ServingStatusNotServing
            }
        };
        match name {
            "" | READINESS_PROBE => self.overall.clone(),
            LIVENESS_PROBE => serving_unless_shutdown(self.alive),
            STARTUP_PROBE => serving_unless_shutdown(self.startup_complete),
            service => self
                .services
                .get(service)
                .cloned()
                .unwrap_or(ServingStatus::ServingStatusUnknown),
        }
    }
}

/// Results of the readiness checkers and when they were taken.
struct DependencySnapshot {
    checks: Arc<Vec<DependencyCheck>>,
    at: Instant,
}

/// What a refresh run hands to everyone who awaits it: the results once the run is done.
type RunResult = Option<Arc<Vec<DependencyCheck>>>;

/// A refresh task that is running or has just finished.
struct InFlight {
    /// The checker generation the run started under.
    generation: u64,
    result: watch::Receiver<RunResult>,
    /// Aborts the run when the reporter (the owner of this entry) is dropped or when a newer
    /// generation replaces the entry.
    _task: AbortOnDrop,
}

/// Aborts the task when dropped (a dropped `JoinHandle` would detach it instead).
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The part of the evaluation that the refresh task shares with the reporter: the dependency
/// cache, the status channel and the views of the reporter state that a status is computed
/// from. It never holds the task, so the reporter dropping the task drops the last reference.
pub(super) struct Core {
    /// Last dependency results; `None` until the first refresh and after a checker is registered.
    cache: RwLock<Option<DependencySnapshot>>,
    /// Bumped when a readiness checker is registered, so a run that started earlier is
    /// recognised as stale.
    generation: AtomicU64,
    /// Orders snapshot computation and sending, see the module docs.
    publish_lock: Mutex<()>,
    /// Current statuses for `subscribe`.
    status_tx: watch::Sender<HealthSnapshot>,
    state: Arc<RwLock<NodeHealthState>>,
    service_status: Arc<RwLock<HashMap<String, ServingStatus>>>,
    readiness_checkers: Arc<RwLock<Vec<Arc<dyn HealthChecker>>>>,
    config: Arc<HealthProbeConfig>,
    /// The queue depth readiness input.
    in_flight: Arc<InFlightRequests>,
}

/// The evaluation state of a reporter (one field of [`PlexSpacesHealthReporter`]).
pub(super) struct Evaluation {
    pub(super) core: Arc<Core>,
    /// The refresh in flight, or the last one that finished.
    in_flight: std::sync::Mutex<Option<InFlight>>,
}

impl Evaluation {
    pub(super) fn new(
        state: Arc<RwLock<NodeHealthState>>,
        service_status: Arc<RwLock<HashMap<String, ServingStatus>>>,
        readiness_checkers: Arc<RwLock<Vec<Arc<dyn HealthChecker>>>>,
        config: Arc<HealthProbeConfig>,
        in_flight: Arc<InFlightRequests>,
    ) -> Self {
        Self {
            core: Arc::new(Core {
                cache: RwLock::new(None),
                generation: AtomicU64::new(0),
                publish_lock: Mutex::new(()),
                status_tx: watch::channel(HealthSnapshot::initial()).0,
                state,
                service_status,
                readiness_checkers,
                config,
                in_flight,
            }),
            in_flight: std::sync::Mutex::new(None),
        }
    }

    /// The readiness checkers' results, re-running them unless the cache is younger than
    /// `max_age`. Concurrent callers share one run, which publishes the statuses when done.
    async fn refresh(&self, max_age: Duration) -> Arc<Vec<DependencyCheck>> {
        if let Some(checks) = self.core.fresh(max_age).await {
            return checks;
        }
        for _ in 0..REFRESH_ATTEMPTS {
            let mut result = self.join_or_start_refresh();
            // Err: the run was cancelled before it finished (a newer generation replaced it).
            let done = result
                .wait_for(Option::is_some)
                .await
                .ok()
                .and_then(|done| done.clone());
            if let Some(checks) = done {
                return checks;
            }
        }
        Arc::new(self.core.failed_checks().await)
    }

    /// The result channel of the refresh in flight if it is current, else of a new one.
    fn join_or_start_refresh(&self) -> watch::Receiver<RunResult> {
        let generation = self.core.generation.load(Ordering::SeqCst);
        let mut slot = self.in_flight.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(run) = slot.as_ref() {
            if run.generation == generation && run.result.borrow().is_none() {
                return run.result.clone();
            }
        }
        let (tx, rx) = watch::channel(None);
        let core = Arc::clone(&self.core);
        let task = tokio::spawn(async move {
            let checks = core.run_and_publish(generation).await;
            tx.send_replace(Some(checks));
        });
        *slot = Some(InFlight {
            generation,
            result: rx.clone(),
            _task: AbortOnDrop(task),
        });
        rx
    }
}

impl Core {
    /// The cached results if they are younger than `max_age`.
    async fn fresh(&self, max_age: Duration) -> Option<Arc<Vec<DependencyCheck>>> {
        let cache = self.cache.read().await;
        cache
            .as_ref()
            .filter(|snapshot| snapshot.at.elapsed() < max_age)
            .map(|snapshot| Arc::clone(&snapshot.checks))
    }

    /// The cached results, an empty list when there are no checkers (nothing to wait for), or
    /// `None` when checkers exist whose results have not been seen yet.
    async fn seen_dependencies(&self) -> Option<Arc<Vec<DependencyCheck>>> {
        if let Some(snapshot) = self.cache.read().await.as_ref() {
            return Some(Arc::clone(&snapshot.checks));
        }
        self.readiness_checkers
            .read()
            .await
            .is_empty()
            .then(|| Arc::new(Vec::new()))
    }

    /// Alive and not shutting down.
    pub(super) async fn is_alive(&self) -> bool {
        let state = self.state.read().await;
        state.is_alive && !state.shutdown_in_progress
    }

    /// The readiness rule over the given dependency results: `(ready, reason when not)`, or
    /// the degraded-mode reason when ready.
    pub(super) async fn evaluate_readiness_with(
        &self,
        checks: &[DependencyCheck],
    ) -> (bool, String) {
        let degraded = match dependency_failures(checks) {
            Ok(degraded) => degraded,
            Err(reason) => return (false, reason),
        };

        let state = self.state.read().await;
        if !state.is_alive || state.shutdown_in_progress || !state.is_ready {
            return (false, state.reason.clone());
        }
        let threshold = queue_depth_threshold(&self.config);
        let in_flight = self.in_flight.count();
        if in_flight > threshold {
            return (
                false,
                format!("Queue depth {} exceeds threshold {}", in_flight, threshold),
            );
        }

        // Non-critical failures leave the node ready; the reason is reported for observability
        // and the detailed health check shows DEGRADED.
        if degraded.is_empty() {
            (true, String::new())
        } else {
            (
                true,
                format!(
                    "Degraded mode: non-critical dependencies unhealthy: {}",
                    degraded.join(", ")
                ),
            )
        }
    }

    /// The overall status from what is cached, never running a checker: what `publish` sends.
    /// `NOT_SERVING` while the dependencies have not been seen.
    async fn cached_overall_status(&self) -> ServingStatus {
        if !self.is_alive().await {
            return ServingStatus::ServingStatusNotServing;
        }
        match self.seen_dependencies().await {
            Some(checks) if self.evaluate_readiness_with(&checks).await.0 => {
                ServingStatus::ServingStatusServing
            }
            _ => ServingStatus::ServingStatusNotServing,
        }
    }

    /// The statuses as of now, from what is cached (no checker runs).
    pub(super) async fn current_snapshot(&self) -> HealthSnapshot {
        let overall = self.cached_overall_status().await;
        let services = self.service_status.read().await.clone();
        let state = self.state.read().await;
        HealthSnapshot {
            overall,
            services,
            alive: state.is_alive,
            startup_complete: state.startup_complete,
            shutting_down: state.shutdown_in_progress,
        }
    }

    /// Computes the current statuses and sends them to subscribers if they changed.
    pub(super) async fn publish(&self) {
        let _ordered = self.publish_lock.lock().await;
        let snapshot = self.current_snapshot().await;
        self.status_tx.send_if_modified(|current| {
            if *current == snapshot {
                return false;
            }
            *current = snapshot;
            true
        });
    }

    /// Adds a readiness checker and forgets the cached results, which lack it. The generation
    /// is bumped first, so a run that started earlier cannot store its results afterwards.
    pub(super) async fn add_checker(&self, checker: Arc<dyn HealthChecker>) {
        self.readiness_checkers.write().await.push(checker);
        self.generation.fetch_add(1, Ordering::SeqCst);
        *self.cache.write().await = None;
    }

    /// One refresh: runs the checkers, stores the results unless a checker was registered
    /// meanwhile, and publishes.
    async fn run_and_publish(&self, generation: u64) -> Arc<Vec<DependencyCheck>> {
        let checks = Arc::new(self.run_dependency_checks().await);
        {
            // The generation is read under the cache lock, which `add_checker` takes after
            // it bumped the generation, so a stale run cannot overwrite the cleared cache.
            let mut cache = self.cache.write().await;
            if self.generation.load(Ordering::SeqCst) == generation {
                *cache = Some(DependencySnapshot {
                    checks: Arc::clone(&checks),
                    at: Instant::now(),
                });
            }
        }
        self.publish().await;
        checks
    }

    /// Runs every readiness checker concurrently and returns the results in registration order.
    async fn run_dependency_checks(&self) -> Vec<DependencyCheck> {
        let checkers: Vec<Arc<dyn HealthChecker>> = self.readiness_checkers.read().await.clone();
        let ctx = HealthCheckContext::default();
        let mut tasks = JoinSet::new();
        let mut index_of_task = HashMap::new();
        for (index, checker) in checkers.iter().enumerate() {
            let checker = Arc::clone(checker);
            let ctx = ctx.clone();
            let task = tasks
                .spawn(async move { (index, check_with_backstop(checker.as_ref(), &ctx).await) });
            index_of_task.insert(task.id(), index);
        }

        let mut results: Vec<Option<DependencyCheck>> = vec![None; checkers.len()];
        while let Some(joined) = tasks.join_next_with_id().await {
            match joined {
                Ok((_, (index, check))) => results[index] = Some(check),
                Err(error) => {
                    tracing::error!(error = %error, "Dependency check task did not complete");
                    if let Some(&index) = index_of_task.get(&error.id()) {
                        results[index] = Some(failed_check(
                            checkers[index].as_ref(),
                            EVALUATION_FAILED.to_string(),
                        ));
                    }
                }
            }
        }
        results
            .into_iter()
            .zip(&checkers)
            .map(|(result, checker)| {
                result.unwrap_or_else(|| {
                    failed_check(checker.as_ref(), EVALUATION_FAILED.to_string())
                })
            })
            .collect()
    }

    /// An unhealthy result for every registered checker, for a refresh that produced none.
    async fn failed_checks(&self) -> Vec<DependencyCheck> {
        self.readiness_checkers
            .read()
            .await
            .iter()
            .map(|checker| failed_check(checker.as_ref(), EVALUATION_FAILED.to_string()))
            .collect()
    }
}

/// The interval between background evaluations: `monitoring_interval`, 5 s when unset or zero,
/// clamped to 1-60 s.
pub(super) fn evaluation_interval(config: &HealthProbeConfig) -> Duration {
    config
        .monitoring_interval
        .clone()
        .and_then(|interval| Duration::try_from(interval).ok())
        .filter(|interval| !interval.is_zero())
        .unwrap_or(DEFAULT_EVALUATION_INTERVAL)
        .clamp(MIN_EVALUATION_INTERVAL, MAX_EVALUATION_INTERVAL)
}

/// Queue depth above which the node reports not ready (the config's, or the default when the
/// config leaves it unset).
pub(super) fn queue_depth_threshold(config: &HealthProbeConfig) -> u64 {
    match config.queue_depth_threshold {
        0 => DEFAULT_QUEUE_DEPTH_THRESHOLD,
        configured => configured,
    }
}

/// `interval` shortened or lengthened by up to [`JITTER_FRACTION`]. Takes the generator so
/// tests can seed it and so the caller's generator is dropped before it awaits.
pub(super) fn next_delay(interval: Duration, rng: &mut impl Rng) -> Duration {
    interval.mul_f64(1.0 + rng.gen_range(-JITTER_FRACTION..=JITTER_FRACTION))
}

impl PlexSpacesHealthReporter {
    /// Subscribes to the node's statuses. The receiver starts at the current snapshot and is
    /// notified whenever a lifecycle event or a dependency refresh changes one.
    pub fn subscribe(&self) -> watch::Receiver<HealthSnapshot> {
        self.evaluation.core.status_tx.subscribe()
    }

    /// Runs the background evaluator until the future is dropped: one evaluation immediately,
    /// then one per jittered evaluation interval. A checker registered meanwhile is picked up
    /// by the next run (or by a probe), the evaluator is not woken for it. The caller owns the
    /// task (spawn it and abort or drop it on shutdown).
    pub async fn run_evaluator(&self) {
        let interval = evaluation_interval(&self.config);
        loop {
            self.evaluate_in_background().await;
            let delay = next_delay(interval, &mut rand::thread_rng());
            tokio::time::sleep(delay).await;
        }
    }

    /// Adds a readiness checker, forgets the cached results (they lack it) and publishes, so
    /// the node is `NOT_SERVING` until the next refresh has seen the checker.
    pub(super) async fn add_readiness_checker(&self, checker: Arc<dyn HealthChecker>) {
        self.evaluation.core.add_checker(checker).await;
        self.publish().await;
    }

    /// One evaluator run: counts a liveness and a readiness probe and re-runs the checkers.
    async fn evaluate_in_background(&self) {
        record_probe(Probe::Liveness, Source::Background);
        record_probe(Probe::Readiness, Source::Background);
        self.refresh_dependencies(Duration::ZERO).await;
    }

    /// How old cached dependency results may be for a probe to accept them: twice the
    /// evaluation interval, so a healthy evaluator always keeps them fresh.
    pub(super) fn max_probe_age(&self) -> Duration {
        evaluation_interval(&self.config) * 2
    }

    /// The readiness checkers' results, re-running them unless the cache is younger than
    /// `max_age`. Concurrent callers share one run. Publishes the statuses when it ran.
    pub(super) async fn refresh_dependencies(
        &self,
        max_age: Duration,
    ) -> Arc<Vec<DependencyCheck>> {
        self.evaluation.refresh(max_age).await
    }

    /// Sends the current statuses to subscribers if they changed.
    pub(super) async fn publish(&self) {
        self.evaluation.core.publish().await;
    }
}

/// Runs one checker through [`run_health_check`], cutting it off [`BACKSTOP_GRACE`] after the
/// context's timeout if the checker did not enforce the timeout itself.
async fn check_with_backstop(
    checker: &dyn HealthChecker,
    ctx: &HealthCheckContext,
) -> DependencyCheck {
    let check = run_health_check(checker, ctx);
    match ctx.timeout {
        Some(limit) => tokio::time::timeout(limit + BACKSTOP_GRACE, check)
            .await
            .unwrap_or_else(|_| {
                failed_check(checker, format!("health check timed out after {limit:?}"))
            }),
        None => check.await,
    }
}

/// An unhealthy result for a checker that produced none.
fn failed_check(checker: &dyn HealthChecker, error_message: String) -> DependencyCheck {
    DependencyCheck {
        name: checker.name().to_string(),
        is_critical: checker.is_critical(),
        status: HealthStatus::HealthStatusUnhealthy as i32,
        error_message,
        checked_at: Some(prost_types::Timestamp::from(SystemTime::now())),
        ..Default::default()
    }
}
