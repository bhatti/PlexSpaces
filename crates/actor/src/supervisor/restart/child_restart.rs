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

use tokio::sync::oneshot;

use super::super::{Supervisor, SupervisorError};
use crate::actor_registry::{ActorExit, WatchedActor};
use crate::child_spec::{ProtoRestartPolicy, StartedChild};
use crate::{ActorId, ActorInstance, ExitReason, RequestContext, RequestContextExt};

/// A started replacement child: the actor, the handle to abort its loop task, and the report
/// of its termination watcher.
type Replacement = (ActorInstance, tokio::task::AbortHandle, oneshot::Receiver<ActorExit>);

/// Longest a supervisor waits for the registry to finish tearing down a stopped instance
/// (monitor DOWN delivery may reach a remote node). A stuck teardown must not hold the restart
/// turn, and with it every other failure of the supervisor, indefinitely.
const RETIRE_TIMEOUT: Duration = Duration::from_secs(10);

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

/// What a group restart decided for a sibling of the failed child, under the children lock.
enum SiblingPlan {
    /// The sibling is gone.
    Gone,
    /// A temporary sibling: stopped with the group and not restarted.
    Terminate {
        scope: RequestContext,
        old_handle: Option<tokio::task::AbortHandle>,
    },
    /// Stop and start again, without charging any restart budget.
    Restart {
        spec: crate::ChildSpec,
        scope: RequestContext,
        old_handle: Option<tokio::task::AbortHandle>,
    },
}

impl Supervisor {
    /// Restart a single actor (one-for-one)
    ///
    /// ## Arguments
    /// * `id` - Actor ID to restart
    /// * `max_restarts` - Maximum number of restarts allowed
    /// * `within_seconds` - Time window for max_restarts
    /// * `exit_reason` - Exit reason for the termination (None if unknown)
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
        });
        let mut members = Vec::with_capacity(group.len());
        for id in group {
            let plan = match (&id == failed).then(|| failed_plan.take()).flatten() {
                Some(plan) => plan,
                None => self.plan_sibling_restart(&id).await,
            };
            members.push((id, plan));
        }

        // Stop everything first, in reverse start order.
        for (id, plan) in members.iter_mut().rev() {
            match plan {
                SiblingPlan::Gone => {}
                // The child stays listed without an instance until the caller reaps it.
                SiblingPlan::Terminate { scope, old_handle }
                | SiblingPlan::Restart { scope, old_handle, .. } => {
                    self.retire_old_instance(id, scope, old_handle.take()).await;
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

    /// Reports an exhausted restart budget of `id`.
    fn report_budget_exceeded(&self, id: &ActorId, max_restarts: u32, within_seconds: u64) {
        error!(
            supervisor_id = %self.id,
            child_id = %id,
            max_restarts = max_restarts,
            within_seconds = within_seconds,
            "Max restarts exceeded for child"
        );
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
        if child.spec.restart_policy() == ProtoRestartPolicy::RestartPolicyTemporary {
            return SiblingPlan::Terminate { scope, old_handle };
        }
        let spec = child.spec.clone();
        drop(children);
        self.stats.write().await.total_restarts += 1;
        SiblingPlan::Restart {
            spec,
            scope,
            old_handle,
        }
    }

    /// Stops the old instance, starts the replacement and reports the restart.
    async fn replace_child(
        &self,
        id: &ActorId,
        spec: crate::ChildSpec,
        scope: RequestContext,
        old_handle: Option<tokio::task::AbortHandle>,
    ) -> Result<(), SupervisorError> {
        self.retire_old_instance(id, &scope, old_handle).await;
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

    /// Stops the old instance if it is still running and waits for its teardown, so the
    /// replacement can register under the same id without the old watcher's cleanup (monitors,
    /// links, registry entries) touching it. A crashed instance was already torn down.
    async fn retire_old_instance(
        &self,
        id: &ActorId,
        scope: &RequestContext,
        old_handle: Option<tokio::task::AbortHandle>,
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
        if tokio::time::timeout(RETIRE_TIMEOUT, teardown).await.is_err() {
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
        let result = self.try_build_replacement(spec, scope).await;
        if result.is_err() {
            self.stats.write().await.failed_restarts += 1;
        }
        result
    }

    async fn try_build_replacement(
        &self,
        spec: &crate::ChildSpec,
        scope: &RequestContext,
    ) -> Result<Replacement, SupervisorError> {
        let mut new_actor = self.instantiate_for_restart(spec).await?;
        self.restore_facets(&mut new_actor, spec).await;

        // Facets are attached, so their lifecycle hooks run during start().
        let handle = new_actor.start().await.map_err(|e| {
            error!(
                supervisor_id = %self.id,
                child_id = %spec.actor_id,
                error = %e,
                "Failed to start actor during restart"
            );
            SupervisorError::RestartFailed(e.to_string())
        })?;
        new_actor
            .register_started(&self.actor_registry, ActorVisibility::ActorVisibilityPublic)
            .await;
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
                let _ = orphan.stop().await;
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
    ) -> Result<ActorInstance, SupervisorError> {
        let started = (spec.start_fn)().await.map_err(|e| {
            error!(
                supervisor_id = %self.id,
                child_id = %spec.actor_id,
                error = %e,
                "Failed to create actor during restart"
            );
            SupervisorError::RestartFailed(e.to_string())
        })?;
        match started {
            StartedChild::Worker { actor, .. } => Ok(*actor),
            StartedChild::Supervisor { .. } => Err(SupervisorError::RestartFailed(
                "Cannot restart actor as supervisor".to_string(),
            )),
        }
    }

    /// Re-attaches the facets declared on the child spec to the replacement actor, before it
    /// starts. A facet that fails to attach is logged and counted; the restart continues.
    async fn restore_facets(&self, new_actor: &mut ActorInstance, spec: &crate::ChildSpec) {
        if spec.proto.facets.is_empty() {
            return;
        }
        let child_id = spec.actor_id.to_string();
        let facets =
            crate::create_facets_from_proto(&spec.proto.facets, &self.facet_registry).await;

        let restore_start = std::time::Instant::now();
        let mut restored_count = 0;
        for facet in facets {
            match new_actor.attach_facet(facet).await {
                Ok(_) => restored_count += 1,
                Err(e) => {
                    warn!(
                        supervisor_id = %self.id,
                        child_id = %child_id,
                        error = %e,
                        "Failed to attach facet during restart (continuing with other facets)"
                    );
                    metrics::counter!("plexspaces_supervisor_facet_restore_errors_total",
                        "tenant_id" => self.scope.tenant_id().to_string(),
                        "namespace" => self.scope.namespace().to_string()
                    )
                    .increment(1);
                }
            }
        }

        let restore_duration = restore_start.elapsed();
        metrics::counter!("plexspaces_supervisor_facets_restored_total",
            "tenant_id" => self.scope.tenant_id().to_string(),
            "namespace" => self.scope.namespace().to_string()
        )
        .increment(restored_count);
        if tracing::enabled!(tracing::Level::DEBUG) {
            debug!(
                child_id = %child_id,
                restored_count = restored_count,
                duration_ms = restore_duration.as_millis(),
                "Restored facets from ChildSpec during restart"
            );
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
