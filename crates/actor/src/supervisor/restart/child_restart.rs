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

//! Restarting a failed worker child.

use std::sync::Arc;
use std::time::Duration;

use plexspaces_proto::actor::v1::ActorVisibility;
use plexspaces_proto::supervision::v1::{SupervisorEvent, SupervisorEventType};
use tracing::{debug, error, warn};

use tokio::sync::{oneshot, RwLock};

use super::super::{Supervisor, SupervisorError};
use crate::actor_registry::{ActorExit, WatchedActor};
use crate::child_spec::{ProtoRestartPolicy, StartedChild};
use crate::{ActorId, ActorInstance, ExitReason, RequestContext, RequestContextExt};

/// A started replacement child: the actor, the handle to abort its loop task, and the report
/// of its termination watcher.
type Replacement = (
    ActorInstance,
    tokio::task::AbortHandle,
    oneshot::Receiver<ActorExit>,
);

/// Reason of `CHILD_RESTART_FAILED` for every failure except the tenant's actor cap (whose own
/// fixed text is used): the cause stays in the error log, never in an event a parent receives.
pub(super) const REPLACEMENT_NOT_STARTED: &str = "the replacement could not be started";

/// Reason of `CHILD_RESTART_FAILED` when a facet the child declares could not be attached.
pub(super) const REPLACEMENT_FACET_FAILED: &str = "a facet of the child could not be attached";

/// Fixed reason when the child's behavior class is no longer registered.
pub(in crate::supervisor) const REPLACEMENT_CLASS_NOT_REGISTERED: &str =
    "the behavior class of the child is not registered";

/// A failed replacement: the error for the caller and the fixed reason for the event.
struct ReplacementFailure {
    error: SupervisorError,
    reason: &'static str,
}

impl From<SupervisorError> for ReplacementFailure {
    fn from(error: SupervisorError) -> Self {
        Self {
            error,
            reason: REPLACEMENT_NOT_STARTED,
        }
    }
}

/// Longest a supervisor waits for the registry to finish tearing down a stopped instance
/// (monitor DOWN delivery may reach a remote node). A stuck teardown must not hold the restart
/// turn, and with it every other failure of the supervisor, indefinitely.
const RETIRE_TIMEOUT: Duration = Duration::from_secs(10);

/// Longest one group restart spends stopping the old generation, however many members it has:
/// a group of stuck teardowns must not hold the restart turn for members x `RETIRE_TIMEOUT`.
pub(in crate::supervisor) const RETIRE_PHASE_TIMEOUT: Duration = Duration::from_secs(15);

/// What `restart_one` decided for a failed child, under the children lock.
enum RestartPlan {
    /// The child is gone, or its policy says not to restart it; no budget was consumed.
    Skip,
    /// The restart budget of the rolling window is spent.
    BudgetExceeded,
    /// Restart now: the spec to rebuild from and the old task, already taken out of the child.
    Restart {
        spec: crate::ChildSpec,
        scope: RequestContext,
        old_handle: Option<tokio::task::AbortHandle>,
    },
}

/// What a graceful stop of a healthy sibling needs: its instance and its own stop budget.
struct SiblingStop {
    actor: Arc<RwLock<ActorInstance>>,
    shutdown_timeout_ms: Option<u64>,
}

/// What a group restart decided for a sibling of the failed child, under the children lock.
enum SiblingPlan {
    /// The sibling is gone.
    Gone,
    /// A temporary sibling: stopped with the group and not restarted.
    Terminate {
        scope: RequestContext,
        old_handle: Option<tokio::task::AbortHandle>,
        /// `None` for the failed child itself: its instance already crashed.
        stop: Option<SiblingStop>,
    },
    /// Stop and start again, without charging any restart budget.
    Restart {
        spec: crate::ChildSpec,
        scope: RequestContext,
        old_handle: Option<tokio::task::AbortHandle>,
        /// `None` for the failed child itself: its instance already crashed.
        stop: Option<SiblingStop>,
    },
}

impl Supervisor {
    /// Restarts child `id` alone (one-for-one) if its policy and `exit_reason` call for it and
    /// fewer than `max_restarts` restarts happened in the last `within_seconds`.
    ///
    /// ## Locking
    /// The children and stats locks are held only while deciding and while committing the
    /// result. Building and starting the replacement, and sending events, run without them,
    /// so a slow `start_fn`, `init` or a full event channel cannot stall the whole supervisor.
    pub(super) async fn restart_one(
        &self,
        id: &ActorId,
        max_restarts: u32,
        within_seconds: u64,
        exit_reason: Option<ExitReason>,
    ) -> Result<(), SupervisorError> {
        let plan = self
            .plan_restart(id, max_restarts, within_seconds, exit_reason.as_ref())
            .await;
        let (spec, scope, old_handle) = match plan {
            RestartPlan::Skip => return Ok(()),
            RestartPlan::BudgetExceeded => {
                self.report_budget_exceeded(id, max_restarts, within_seconds);
                return Err(SupervisorError::MaxRestartsExceeded);
            }
            RestartPlan::Restart {
                spec,
                scope,
                old_handle,
            } => (spec, scope, old_handle),
        };

        self.replace_child(id, spec, scope, old_handle).await
    }

    /// Restarts a group after the failure of `failed` (one-for-all and rest-for-one), with
    /// OTP semantics. `group` lists the children to restart in start order and includes
    /// `failed`.
    ///
    /// The failure is one restart event: `failed` alone is judged by its own policy and exit
    /// reason and charged against its restart budget; when it is not restarted the siblings
    /// are left alone. Once it is, every sibling is stopped and started again whatever its own
    /// policy and without spending its own budget, except a temporary sibling, which is
    /// stopped and not restarted.
    ///
    /// The group is stopped completely, last started first, before any member starts again in
    /// start order, so a restarted member never runs next to a member of the old generation
    /// it depends on (or that depends on it). Every member is attempted even if an earlier
    /// one cannot be restarted, so the group is never left half restarted behind the first
    /// error; the first error is returned.
    pub(super) async fn restart_group(
        &self,
        failed: &ActorId,
        group: Vec<ActorId>,
        max_restarts: u32,
        within_seconds: u64,
        exit_reason: Option<ExitReason>,
    ) -> Result<(), SupervisorError> {
        let plan = self
            .plan_restart(failed, max_restarts, within_seconds, exit_reason.as_ref())
            .await;
        let (spec, scope, old_handle) = match plan {
            RestartPlan::Skip => return Ok(()),
            RestartPlan::BudgetExceeded => {
                self.report_budget_exceeded(failed, max_restarts, within_seconds);
                return Err(SupervisorError::MaxRestartsExceeded);
            }
            RestartPlan::Restart {
                spec,
                scope,
                old_handle,
            } => (spec, scope, old_handle),
        };

        let mut failed_plan = Some(SiblingPlan::Restart {
            spec,
            scope,
            old_handle,
            stop: None,
        });
        let mut members = Vec::with_capacity(group.len());
        for id in group {
            let plan = match (&id == failed).then(|| failed_plan.take()).flatten() {
                Some(plan) => plan,
                None => self.plan_sibling_restart(&id).await,
            };
            members.push((id, plan));
        }

        // Stop everything first, in reverse start order, all within one shared deadline.
        let phase_deadline = tokio::time::Instant::now() + RETIRE_PHASE_TIMEOUT;
        for (id, plan) in members.iter_mut().rev() {
            match plan {
                SiblingPlan::Gone => {}
                // A restarted child stays listed without an instance until its replacement starts.
                SiblingPlan::Restart {
                    scope,
                    old_handle,
                    stop,
                    ..
                } => {
                    self.stop_member(id, scope, old_handle, stop, phase_deadline)
                        .await;
                }
                // Stopped for good: not listed afterwards, so it is not mistaken for a restart
                // that failed (the reap marks the supervisor failed for those).
                SiblingPlan::Terminate {
                    scope,
                    old_handle,
                    stop,
                } => {
                    self.stop_member(id, scope, old_handle, stop, phase_deadline)
                        .await;
                    self.children.write().await.shift_remove(id);
                    self.unregister_child_relationship(scope, id).await;
                    self.emit(
                        SupervisorEventType::SupervisorEventChildStopped,
                        id.to_string(),
                    );
                }
            }
        }

        // Then start the members that come back, in start order.
        let mut first_error = None;
        for (id, plan) in members {
            if let SiblingPlan::Restart { spec, scope, .. } = plan {
                if let Err(e) = self.start_replacement(&id, spec, scope).await {
                    first_error.get_or_insert(e);
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Stops the old instance of a group member: through its actor when the plan has one, else by
    /// retiring the task alone.
    async fn stop_member(
        &self,
        id: &ActorId,
        scope: &RequestContext,
        old_handle: &mut Option<tokio::task::AbortHandle>,
        stop: &Option<SiblingStop>,
        phase_deadline: tokio::time::Instant,
    ) {
        match stop {
            Some(stop) => {
                self.stop_sibling(id, scope, old_handle.take(), stop, phase_deadline)
                    .await
            }
            None => {
                self.retire_old_instance(id, scope, old_handle.take(), phase_deadline)
                    .await
            }
        }
    }

    /// Starts again every child left without an instance by a failed replacement, in start
    /// order. Each attempt is charged to the child's restart budget, like the first one; a
    /// spent budget ends the retries with `MaxRestartsExceeded`. The caller holds the turn.
    pub(super) async fn retry_unstarted_children(&self) -> Result<(), SupervisorError> {
        let (max_restarts, within_seconds) = self.strategy.read().await.restart_budget();
        let unstarted: Vec<ActorId> = self
            .children
            .read()
            .await
            .iter()
            .filter(|(_, child)| child.handle.is_none())
            .map(|(id, _)| id.clone())
            .collect();
        let mut outcome = Ok(());
        for id in unstarted {
            let attempt = match self.plan_retry(&id, max_restarts, within_seconds).await {
                RestartPlan::Skip => Ok(()),
                RestartPlan::BudgetExceeded => {
                    self.report_budget_exceeded(&id, max_restarts, within_seconds);
                    Err(SupervisorError::MaxRestartsExceeded)
                }
                RestartPlan::Restart { spec, scope, .. } => {
                    self.start_replacement(&id, spec, scope).await
                }
            };
            // The budget running out outranks a start that merely failed again.
            outcome = match (outcome, attempt) {
                (Err(SupervisorError::MaxRestartsExceeded), _) => {
                    Err(SupervisorError::MaxRestartsExceeded)
                }
                (_, Err(e @ SupervisorError::MaxRestartsExceeded)) => Err(e),
                (first @ Err(_), _) => first,
                (Ok(()), attempt) => attempt,
            };
        }
        outcome
    }

    /// Charges a retry of the instance-less child `id` against its rolling budget.
    async fn plan_retry(
        &self,
        id: &ActorId,
        max_restarts: u32,
        within_seconds: u64,
    ) -> RestartPlan {
        let mut children = self.children.write().await;
        let Some(child) = children.get_mut(id).filter(|child| child.handle.is_none()) else {
            return RestartPlan::Skip;
        };
        let now = tokio::time::Instant::now();
        let window = Duration::from_secs(within_seconds);
        child
            .restart_timestamps
            .retain(|&at| now.duration_since(at) < window);
        if child.restart_timestamps.len() >= max_restarts as usize {
            return RestartPlan::BudgetExceeded;
        }
        child.restart_timestamps.push(now);
        let plan = RestartPlan::Restart {
            spec: child.spec.clone(),
            scope: child.scope.clone(),
            old_handle: None,
        };
        drop(children);
        self.stats.write().await.total_restarts += 1;
        plan
    }

    /// Reports an exhausted restart budget of `id`.
    pub(super) fn report_budget_exceeded(
        &self,
        id: &ActorId,
        max_restarts: u32,
        within_seconds: u64,
    ) {
        error!(
            supervisor_id = %self.id,
            child_id = %id,
            max_restarts = max_restarts,
            within_seconds = within_seconds,
            "Max restarts exceeded for child"
        );
        self.mark_failed();
        self.emit(
            SupervisorEventType::SupervisorEventMaxRestartsExceeded,
            id.to_string(),
        );
    }

    /// Decides what a group restart does with a sibling of the failed child: restart it, or
    /// stop it for good when it is temporary. Takes its old task out of the child.
    async fn plan_sibling_restart(&self, id: &ActorId) -> SiblingPlan {
        let mut children = self.children.write().await;
        let Some(child) = children.get_mut(id) else {
            return SiblingPlan::Gone;
        };
        let scope = child.scope.clone();
        let old_handle = child.handle.take();
        let stop = Some(SiblingStop {
            actor: child.actor.clone(),
            shutdown_timeout_ms: child.spec.shutdown_timeout_ms(),
        });
        if child.spec.restart_policy() == ProtoRestartPolicy::RestartPolicyTemporary {
            return SiblingPlan::Terminate {
                scope,
                old_handle,
                stop,
            };
        }
        let spec = child.spec.clone();
        drop(children);
        self.stats.write().await.total_restarts += 1;
        SiblingPlan::Restart {
            spec,
            scope,
            old_handle,
            stop,
        }
    }

    /// Restarts `id` on request through the path of a crash restart (fresh instance, spec
    /// facets, registration, exit watch). The request is not a failure, so no budget is charged.
    pub async fn restart_child(&self, id: &ActorId) -> Result<(), SupervisorError> {
        let _turn = self.restart_turn.lock().await;
        let (spec, scope, old_handle) = {
            let mut children = self.children.write().await;
            let child = children
                .get_mut(id)
                .ok_or_else(|| SupervisorError::ChildNotFound(id.clone()))?;
            (child.spec.clone(), child.scope.clone(), child.handle.take())
        };
        self.stats.write().await.total_restarts += 1;
        self.replace_child(id, spec, scope, old_handle).await
    }

    /// Stops the old instance, starts the replacement and reports the restart.
    async fn replace_child(
        &self,
        id: &ActorId,
        spec: crate::ChildSpec,
        scope: RequestContext,
        old_handle: Option<tokio::task::AbortHandle>,
    ) -> Result<(), SupervisorError> {
        let phase_deadline = tokio::time::Instant::now() + RETIRE_TIMEOUT;
        self.retire_old_instance(id, &scope, old_handle, phase_deadline)
            .await;
        self.start_replacement(id, spec, scope).await
    }

    /// Starts the replacement of a retired instance and reports the restart. A replacement
    /// whose child was removed meanwhile is discarded and reported as nothing.
    async fn start_replacement(
        &self,
        id: &ActorId,
        spec: crate::ChildSpec,
        scope: RequestContext,
    ) -> Result<(), SupervisorError> {
        let (new_actor, handle, exit) = self.build_replacement(&spec, &scope).await?;
        let Some(restart_count) = self
            .commit_restart(id, new_actor, handle, exit, &scope)
            .await
        else {
            return Ok(());
        };

        if tracing::enabled!(tracing::Level::DEBUG) {
            debug!(child_id = %id, restart_count, "Child restarted successfully");
        }
        metrics::counter!("plexspaces_supervisor_child_restarted_total",
            "tenant_id" => scope.tenant_id().to_string(),
            "namespace" => scope.namespace().to_string()
        )
        .increment(1);
        self.publish(SupervisorEvent {
            event_type: SupervisorEventType::SupervisorEventChildRestarted as i32,
            actor_id: id.to_string(),
            restart_count,
            ..Default::default()
        });
        Ok(())
    }

    /// Records how long a failure held the restart turn: while it is held no other failure of
    /// this supervisor is handled, so a long hold is the signal to size groups or timeouts.
    pub(super) fn record_turn_hold(&self, held: Duration) {
        let scope = self.scope();
        metrics::histogram!("plexspaces_supervisor_restart_turn_seconds",
            "tenant_id" => scope.tenant_id().to_string(),
            "namespace" => scope.namespace().to_string()
        )
        .record(held.as_secs_f64());
    }

    /// Stops a healthy sibling through its own shutdown path (behavior and facet hooks, mailbox
    /// drain) within its stop budget, as a supervisor shutdown does; it did not fail, so it is
    /// not cut off. Bounded in total like [`Self::retire_old_instance`].
    async fn stop_sibling(
        &self,
        id: &ActorId,
        scope: &RequestContext,
        old_handle: Option<tokio::task::AbortHandle>,
        stop: &SiblingStop,
        phase_deadline: tokio::time::Instant,
    ) {
        let now = tokio::time::Instant::now();
        let deadline = (now + self.default_shutdown_timeout()).min(phase_deadline);
        let graceful = self.stop_child(
            id,
            scope,
            &stop.actor,
            old_handle,
            stop.shutdown_timeout_ms,
            deadline,
        );
        let bound = (now + self.default_shutdown_timeout() + RETIRE_TIMEOUT).min(phase_deadline);
        if tokio::time::timeout_at(bound, graceful).await.is_err() {
            warn!(supervisor_id = %self.id, child_id = %id, "Sibling stop timed out; restarting anyway");
        }
    }

    /// Stops the old instance if it is still running and waits for its teardown, so the
    /// replacement can register under the same id without the old watcher's cleanup (monitors,
    /// links, registry entries) touching it. A crashed instance was already torn down.
    async fn retire_old_instance(
        &self,
        id: &ActorId,
        scope: &RequestContext,
        old_handle: Option<tokio::task::AbortHandle>,
        phase_deadline: tokio::time::Instant,
    ) {
        let ticket = self
            .actor_registry
            .request_stop(scope, id, ExitReason::Shutdown);
        if let Some(handle) = old_handle {
            handle.abort();
        }
        let teardown = self
            .actor_registry
            .complete_stop(scope, id, ticket, ExitReason::Shutdown);
        let bound = (tokio::time::Instant::now() + RETIRE_TIMEOUT).min(phase_deadline);
        if tokio::time::timeout_at(bound, teardown).await.is_err() {
            warn!(
                supervisor_id = %self.id,
                child_id = %id,
                "Teardown of the old instance timed out; restarting without waiting for it"
            );
            metrics::counter!("plexspaces_supervisor_retire_timeouts_total",
                "tenant_id" => scope.tenant_id().to_string(),
                "namespace" => scope.namespace().to_string()
            )
            .increment(1);
        }
    }

    /// Decides whether `id` is restarted and, if so, charges the restart against its rolling
    /// budget. The restart policy is checked first: a child that is not restarted (temporary,
    /// or transient after a normal exit) must not consume budget nor fail with
    /// `MaxRestartsExceeded`.
    async fn plan_restart(
        &self,
        id: &ActorId,
        max_restarts: u32,
        within_seconds: u64,
        exit_reason: Option<&ExitReason>,
    ) -> RestartPlan {
        let mut children = self.children.write().await;
        let Some(child) = children.get_mut(id) else {
            return RestartPlan::Skip;
        };
        if !self.policy_restarts(child.spec.restart_policy(), id, exit_reason) {
            return RestartPlan::Skip;
        }

        let now = tokio::time::Instant::now();
        let window = Duration::from_secs(within_seconds);
        child
            .restart_timestamps
            .retain(|&restart_time| now.duration_since(restart_time) < window);
        if child.restart_timestamps.len() >= max_restarts as usize {
            return RestartPlan::BudgetExceeded;
        }
        child.restart_timestamps.push(now);

        let plan = RestartPlan::Restart {
            spec: child.spec.clone(),
            scope: child.scope.clone(),
            old_handle: child.handle.take(),
        };
        // Lock order everywhere: the children lock is released before the stats lock is taken.
        drop(children);
        self.stats.write().await.total_restarts += 1;
        plan
    }

    /// Whether the restart policy restarts a child that exited with `exit_reason`.
    fn policy_restarts(
        &self,
        policy: ProtoRestartPolicy,
        id: &ActorId,
        exit_reason: Option<&ExitReason>,
    ) -> bool {
        match policy {
            // Permanent restarts whatever the exit reason; backoff is applied by the caller.
            ProtoRestartPolicy::RestartPolicyPermanent
            | ProtoRestartPolicy::RestartPolicyUnspecified
            | ProtoRestartPolicy::RestartPolicyExponentialBackoff => true,
            ProtoRestartPolicy::RestartPolicyTransient => {
                if exit_reason.is_none() {
                    warn!(
                        supervisor_id = %self.id,
                        child_id = %id,
                        "Exit reason unknown for Transient actor, assuming abnormal (restarting)"
                    );
                }
                should_restart_transient(exit_reason)
            }
            ProtoRestartPolicy::RestartPolicyTemporary => false,
        }
    }

    /// Builds, starts and registers the replacement actor. Failures count as failed restarts.
    async fn build_replacement(
        &self,
        spec: &crate::ChildSpec,
        scope: &RequestContext,
    ) -> Result<Replacement, SupervisorError> {
        match self.try_build_replacement(spec, scope).await {
            Ok(replacement) => Ok(replacement),
            Err(failure) => {
                self.stats.write().await.failed_restarts += 1;
                // One choke point, so no failure cause (start, init, cap) can leave a subscriber
                // seeing a crash and then silence.
                self.report_restart_failed(&spec.actor_id.to_string(), failure.reason);
                Err(failure.error)
            }
        }
    }

    /// Publishes that the replacement of `child_id` could not be started. The reason is a fixed
    /// text: the error itself (runtime and storage messages) stays in the error log.
    pub(super) fn report_restart_failed(&self, child_id: &str, reason: &'static str) {
        self.publish(SupervisorEvent {
            event_type: SupervisorEventType::SupervisorEventChildRestartFailed as i32,
            actor_id: child_id.to_string(),
            reason: reason.to_string(),
            ..Default::default()
        });
    }

    async fn try_build_replacement(
        &self,
        spec: &crate::ChildSpec,
        scope: &RequestContext,
    ) -> Result<Replacement, ReplacementFailure> {
        let mut new_actor = self.instantiate_for_restart(spec).await?;
        self.attach_spec_facets(&mut new_actor, spec)
            .await
            .map_err(|error| ReplacementFailure {
                error,
                reason: REPLACEMENT_FACET_FAILED,
            })?;

        // Facets are attached, so their lifecycle hooks run during start().
        let started = new_actor.start().await.map_err(|e| {
            error!(
                supervisor_id = %self.id,
                child_id = %spec.actor_id,
                error = %e,
                "Failed to start actor during restart"
            );
            SupervisorError::RestartFailed(e.to_string())
        });
        let handle = match started {
            Ok(handle) => handle,
            Err(e) => {
                self.detach_all_facets(&new_actor).await;
                return Err(e.into());
            }
        };
        if let Err(e) = new_actor
            .register_started(&self.actor_registry, ActorVisibility::ActorVisibilityPublic)
            .await
        {
            // A started actor with no registry entry: stop it and undo its facets.
            handle.abort();
            self.detach_all_facets(&new_actor).await;
            return Err(ReplacementFailure {
                // The cap's refusal text is fixed and says why; any other registry error may not.
                reason: match &e {
                    crate::ActorRegistryError::LimitReached(text) => text,
                    _ => REPLACEMENT_NOT_STARTED,
                },
                error: SupervisorError::RestartFailed(e.to_string()),
            });
        }
        let abort_handle = handle.abort_handle();
        let exit = self
            .actor_registry
            .watch_actor_termination(WatchedActor {
                scope: scope.clone(),
                actor_id: spec.actor_id.clone(),
                join_handle: handle,
                exit_reason: new_actor.exit_reason(),
            })
            .await;
        Ok((new_actor, abort_handle, exit))
    }

    /// Installs the started replacement into the child entry and returns the new restart
    /// count. If the child was removed while the replacement started, the replacement is
    /// stopped and unregistered instead and `None` is returned: nothing was restarted.
    async fn commit_restart(
        &self,
        id: &ActorId,
        new_actor: ActorInstance,
        handle: tokio::task::AbortHandle,
        exit: oneshot::Receiver<ActorExit>,
        scope: &RequestContext,
    ) -> Option<u32> {
        let instance = handle.id();
        let committed = {
            let mut children = self.children.write().await;
            match children.get_mut(id) {
                Some(child) => {
                    child.actor = Arc::new(tokio::sync::RwLock::new(new_actor));
                    child.handle = Some(handle);
                    child.restart_count += 1;
                    child.last_restart = Some(tokio::time::Instant::now());
                    Ok(child.restart_count)
                }
                None => Err((new_actor, handle)),
            }
        };
        match committed {
            Ok(restart_count) => {
                self.stats.write().await.successful_restarts += 1;
                self.supervise_exit(id.clone(), instance, exit);
                Some(restart_count)
            }
            Err((mut orphan, orphan_handle)) => {
                let ticket = self
                    .actor_registry
                    .request_stop(scope, id, ExitReason::Shutdown);
                // Bounded: a hung `terminate` must not hold the restart turn, and the abort
                // below ends the task whatever the graceful stop did.
                let _ = tokio::time::timeout(RETIRE_TIMEOUT, orphan.stop()).await;
                orphan_handle.abort();
                self.actor_registry
                    .complete_stop(scope, id, ticket, ExitReason::Shutdown)
                    .await;
                None
            }
        }
    }

    /// Creates the replacement actor through the child's start function. Only workers can be
    /// restarted as actors.
    async fn instantiate_for_restart(
        &self,
        spec: &crate::ChildSpec,
    ) -> Result<ActorInstance, ReplacementFailure> {
        let started = (spec.start_fn)().await.map_err(|e| {
            error!(
                supervisor_id = %self.id,
                child_id = %spec.actor_id,
                error = %e,
                "Failed to create actor during restart"
            );
            match e {
                // The cap's refusal text is fixed and says why; any other error may not.
                crate::ActorError::LimitReached(text) => ReplacementFailure {
                    reason: text,
                    error: SupervisorError::ActorLimitReached(text),
                },
                crate::ActorError::ClassNotRegistered(class) => ReplacementFailure {
                    reason: REPLACEMENT_CLASS_NOT_REGISTERED,
                    error: SupervisorError::ActorClassNotRegistered(class),
                },
                other => SupervisorError::RestartFailed(other.to_string()).into(),
            }
        })?;
        match started {
            StartedChild::Worker { actor, .. } => Ok(*actor),
            StartedChild::Supervisor { .. } => Err(SupervisorError::RestartFailed(
                "Cannot restart actor as supervisor".to_string(),
            )
            .into()),
        }
    }
}

/// Whether a transient child is restarted after exiting with `exit_reason`.
///
/// Erlang/OTP semantics: only abnormal exits restart a transient child. Normal and shutdown
/// exits do not, error and kill do, and a linked exit counts as abnormal only if the linked
/// actor's own reason was. An unknown reason is treated as abnormal, so a child is never left
/// dead because its cause could not be determined.
pub(super) fn should_restart_transient(exit_reason: Option<&ExitReason>) -> bool {
    match exit_reason {
        None => true,
        Some(ExitReason::Normal | ExitReason::Shutdown) => false,
        Some(ExitReason::Error(_) | ExitReason::Killed) => true,
        Some(ExitReason::Linked { reason, .. }) => {
            matches!(reason.as_ref(), ExitReason::Error(_) | ExitReason::Killed)
        }
    }
}
