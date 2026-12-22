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

//! Adding and removing worker children.
//!
//! `add_child` runs in its own task so a caller that times out cannot cancel it half-way and
//! leave a running actor that nobody owns.

use std::sync::Arc;

use plexspaces_proto::actor::v1::ActorVisibility;
use plexspaces_proto::supervision::v1::SupervisorEventType;
use tracing::{error, instrument, trace, Instrument};

use super::super::{SupervisedActor, Supervisor, SupervisorError};
use crate::actor_registry::{ActorExit, WatchedActor};
use crate::child_spec::StartedChild;
use crate::{ActorId, ActorInstance, ActorRef, RequestContext, RequestContextExt};

impl Supervisor {
    /// Starts a worker from `spec` and supervises it. Returns a registry-routed `ActorRef`, so it
    /// keeps working after the child is restarted. Fails if a child with that id exists or the
    /// supervisor is shutting down.
    #[instrument(
        skip(self, spec),
        fields(
            supervisor_id = %self.id,
            child_id = %spec.actor_id,
            facet_count = tracing::field::Empty,
            facets = tracing::field::Empty
        )
    )]
    pub async fn add_child(&self, spec: crate::ChildSpec) -> Result<ActorRef, SupervisorError> {
        // Its own task: a caller that gives up (a start timeout) must not cancel the child
        // between `start()` and the map insert, which would leave a running actor nobody owns.
        let supervisor = self.clone();
        let adding =
            tokio::spawn(async move { supervisor.add_child_task(spec).await }.in_current_span());
        adding.await.unwrap_or_else(|e| {
            error!(supervisor_id = %self.id, "The task adding a child did not finish");
            Err(SupervisorError::ActorCreationFailed(if e.is_panic() {
                "the child's start panicked".to_string()
            } else {
                "the child's start was cancelled".to_string()
            }))
        })
    }

    /// The body of [`Self::add_child`], run to completion in its own task.
    async fn add_child_task(&self, spec: crate::ChildSpec) -> Result<ActorRef, SupervisorError> {
        let child_id = spec.actor_id.clone();
        spec.shutdown_timeout()?;
        self.ensure_open()?;
        // Before the start: an overwritten entry would strand the first child's actor.
        if self.children.read().await.contains_key(&child_id) {
            return Err(SupervisorError::ConfigError(format!(
                "child {child_id} is already supervised here"
            )));
        }
        self.record_child_facets(&spec);

        let mut actor = self.instantiate_worker(&spec).await?;
        // Before `start()`, so the facets' lifecycle hooks run during init.
        self.attach_spec_facets(&mut actor, &spec).await?;
        // Routed through the registry, not bound to this mailbox: a restart replaces the mailbox
        // (mail queued in memory is lost), and the reference must reach the new one.
        let actor_ref = ActorRef::routed(
            child_id.clone(),
            actor.context().tenant_id.clone(),
            actor.context().namespace.clone(),
            Arc::clone(&self.actor_registry),
            ActorVisibility::ActorVisibilityPublic,
        );
        // tenant-source: the supervised child's own tenant and namespace.
        let scope = RequestContext::new_without_auth(
            actor.context().tenant_id.clone(),
            actor.context().namespace.clone(),
        );
        let (abort_handle, exit) = match self.start_and_watch(&mut actor, &scope, &child_id).await {
            Ok(started) => started,
            Err(e) => {
                // The facets' on_attach ran: undo it, nothing else owns this actor.
                self.detach_all_facets(&actor).await;
                return Err(e);
            }
        };
        let instance = abort_handle.id();

        let actor = Arc::new(tokio::sync::RwLock::new(actor));
        // Checked again under the children lock: a shutdown that began during the start has
        // already taken its snapshot of the children, so a child inserted now would run unowned.
        // Rejected: only the check before the start (the start can take as long as it likes).
        let mut children = self.children.write().await;
        if let Err(refusal) = self.ensure_open() {
            drop(children);
            self.stop_child(
                &child_id,
                &scope,
                &actor,
                Some(abort_handle),
                spec.shutdown_timeout_ms(),
                self.default_deadline(),
            )
            .await;
            return Err(refusal);
        }
        self.declared
            .write()
            .await
            .insert(child_id.clone(), spec.clone());
        children.insert(
            child_id.clone(),
            SupervisedActor {
                start_seq: self.next_start_seq(),
                actor,
                handle: Some(abort_handle),
                restart_count: 0,
                last_restart: None,
                restart_timestamps: Vec::new(),
                spec,
                scope: scope.clone(),
            },
        );
        drop(children);

        self.register_child_relationship(&scope, &child_id).await;
        // After the child is in the map, so an immediate crash finds it to restart.
        self.supervise_exit(child_id.clone(), instance, exit);
        metrics::counter!("plexspaces_supervisor_child_started_total",
            "tenant_id" => scope.tenant_id().to_string(),
            "namespace" => scope.namespace().to_string()
        )
        .increment(1);
        self.emit(
            SupervisorEventType::SupervisorEventChildStarted,
            child_id.to_string(),
        );
        Ok(actor_ref)
    }

    /// Starts the child, registers it and arms its termination watcher. Returns the handle that
    /// aborts its loop task and the receiver of the watcher's exit report.
    async fn start_and_watch(
        &self,
        actor: &mut ActorInstance,
        scope: &RequestContext,
        child_id: &ActorId,
    ) -> Result<
        (
            tokio::task::AbortHandle,
            tokio::sync::oneshot::Receiver<ActorExit>,
        ),
        SupervisorError,
    > {
        let handle = actor
            .start()
            .await
            .map_err(|e| SupervisorError::ActorCreationFailed(e.to_string()))?;
        if let Err(e) = actor
            .register_started(&self.actor_registry, ActorVisibility::ActorVisibilityPublic)
            .await
        {
            // Same as a failed replacement: a started actor with no registry entry is stopped.
            handle.abort();
            return Err(match e {
                crate::ActorRegistryError::LimitReached(text) => {
                    SupervisorError::ActorLimitReached(text)
                }
                other => SupervisorError::ActorCreationFailed(other.to_string()),
            });
        }
        let abort_handle = handle.abort_handle();
        let exit = self
            .actor_registry
            .watch_actor_termination(WatchedActor {
                scope: scope.clone(),
                actor_id: child_id.clone(),
                join_handle: handle,
                exit_reason: actor.exit_reason(),
            })
            .await;
        Ok((abort_handle, exit))
    }

    /// Stops a child and removes it from the supervisor and, through the termination teardown
    /// (monitors get DOWN), from the actor registry.
    ///
    /// The graceful stop runs before the abort, because aborting the loop task first would
    /// cancel the in-flight handler and the mailbox drain.
    #[instrument(skip(self), fields(supervisor_id = %self.id, child_id = %id))]
    pub async fn remove_child(&self, id: &ActorId) -> Result<(), SupervisorError> {
        // A removed child is not declared any more, so a rebuild does not bring it back.
        let declared = self.declared.write().await.shift_remove(id).is_some();
        let Some(mut child) = self.children.write().await.shift_remove(id) else {
            // Gone for good earlier: only its declaration was left to remove.
            return if declared {
                Ok(())
            } else {
                Err(SupervisorError::ChildNotFound(id.clone()))
            };
        };
        self.unregister_child_relationship(&child.scope, id).await;

        let shutdown_timeout_ms = child.spec.shutdown_timeout_ms();
        let deadline = self.default_deadline();
        self.stop_child(
            id,
            &child.scope,
            &child.actor,
            child.handle.take(),
            shutdown_timeout_ms,
            deadline,
        )
        .await;
        self.emit(
            SupervisorEventType::SupervisorEventChildStopped,
            id.to_string(),
        );
        Ok(())
    }

    /// Refuses new children once a shutdown has begun: the shutdown has already taken its
    /// snapshot of the children, so a later one would run unowned.
    pub(super) fn ensure_open(&self) -> Result<(), SupervisorError> {
        if *self.shutting_down.borrow() {
            return Err(SupervisorError::ActorCreationFailed(
                "the supervisor is shutting down".to_string(),
            ));
        }
        Ok(())
    }

    /// Records the child's facets on the current span and in the trace log.
    fn record_child_facets(&self, spec: &crate::ChildSpec) {
        let span = tracing::Span::current();
        let trace_enabled = tracing::enabled!(tracing::Level::TRACE);
        // The joined list is only built when something will read it.
        if span.is_disabled() && !trace_enabled {
            return;
        }
        let facet_list = spec
            .proto
            .facets
            .iter()
            .map(|f| f.r#type.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        span.record("facet_count", spec.proto.facets.len());
        if !facet_list.is_empty() {
            span.record("facets", facet_list.as_str());
        }
        if trace_enabled {
            trace!(
                supervisor_id = %self.id,
                child_id = %spec.actor_id,
                restart_policy = ?spec.restart_policy(),
                role = %spec.role(),
                facet_count = spec.proto.facets.len(),
                facets = %facet_list,
                "Adding child to supervisor"
            );
        }
    }

    /// Creates the child's actor through its spec's start function. Only workers can be
    /// added with `add_child`.
    async fn instantiate_worker(
        &self,
        spec: &crate::ChildSpec,
    ) -> Result<ActorInstance, SupervisorError> {
        let started = (spec.start_fn)().await.map_err(|e| {
            error!(
                supervisor_id = %self.id,
                child_id = %spec.actor_id,
                error = %e,
                "Failed to create actor via factory"
            );
            match e {
                // Typed so a deploy answers RESOURCE_EXHAUSTED, not a generic failure.
                crate::ActorError::LimitReached(text) => SupervisorError::ActorLimitReached(text),
                crate::ActorError::ClassNotRegistered(class) => {
                    SupervisorError::ActorClassNotRegistered(class)
                }
                other => SupervisorError::ActorCreationFailed(other.to_string()),
            }
        })?;
        match started {
            StartedChild::Worker { actor, .. } => Ok(*actor),
            StartedChild::Supervisor { .. } => Err(SupervisorError::ActorCreationFailed(
                "add_child expects Worker child, use add_supervisor for Supervisor children"
                    .to_string(),
            )),
        }
    }
}
