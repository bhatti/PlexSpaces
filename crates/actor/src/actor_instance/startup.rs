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

//! Actor startup: the ordered activation sequence that ends by spawning the message loop.

use std::sync::Arc;
use std::time::Instant;

use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio::task::JoinHandle;

use super::message_loop::{LoopExitGuard, MessageLoop};
use super::metrics::{error_kind, report_facet_errors, ActorHotMetrics, ActorLabels};
use super::state::{begin_transition, can_start, transition, LoopHandle};
use super::{ActorInstance, ActorState};
use crate::actor_registry::MessageTypeLabels;
use crate::virtual_actor_manager::AccessHandle;
use crate::{ActorError, RequestContext, RequestContextExt};

impl ActorInstance {
    /// Starts the actor and returns the handle of its message loop.
    ///
    /// The caller (node or supervisor) owns the returned `JoinHandle` and detects termination
    /// by awaiting it, like a monitor on an Erlang pid. The handle completes when the loop
    /// exits, normally or by panic; a loop that ends itself (EXIT signal, poisoned instance) has
    /// already torn the actor down by then.
    ///
    /// Steps, in order:
    /// 1. state becomes `Activating`;
    /// 2. `Actor::init` runs; on failure the actor is `Failed` with the error as its message and
    ///    the error is returned (the caller must not register the actor);
    /// 3. facets receive `on_init_complete` (errors are logged and counted, not fatal);
    /// 4. the behavior receives `on_facets_ready` (errors are logged and counted, not fatal);
    /// 5. the actor becomes `Active`;
    /// 6. the message loop is spawned and `start` returns once the loop task is running.
    ///
    /// Facets are attached before `start` (by the factory), so steps 3 and 4 see all of them.
    ///
    /// # Example
    /// ```ignore
    /// let mut actor = ActorInstance::new(...);
    /// let handle = actor.start().await?;
    /// match handle.await {
    ///     Ok(()) => println!("Actor terminated normally"),
    ///     Err(e) if e.is_panic() => println!("Actor panicked: {e:?}"),
    ///     Err(e) => println!("Actor cancelled: {e:?}"),
    /// }
    /// ```
    pub async fn start(&mut self) -> Result<JoinHandle<()>, ActorError> {
        let labels = ActorLabels::new(&self.context);
        self.begin_start(&labels).await?;

        self.run_init(&labels).await?;
        self.notify_facets_init_complete(&labels).await;
        self.notify_behavior_facets_ready(&labels).await;
        self.on_activate(&labels).await;
        self.spawn_message_loop(labels).await
    }

    /// Step 1: checks the actor can start and moves it to `Activating` in one critical section,
    /// so a stop that arrives while the actor is starting sees `Activating` and does nothing.
    async fn begin_start(&self, labels: &ActorLabels) -> Result<(), ActorError> {
        begin_transition(&self.state, labels, can_start, ActorState::ActorStateActivating)
            .await
            .map_err(|current| {
                tracing::warn!(actor_id = %self.id, state = ?current, "Actor cannot start in its current state");
                ActorError::InvalidState(format!("Cannot start actor in state {current:?}"))
            })
    }

    /// Step 2: runs `Actor::init` and records its outcome.
    ///
    /// On failure the message is stored before the state flips to `Failed`, so a reader that
    /// sees `Failed` always finds the cause.
    async fn run_init(&self, labels: &ActorLabels) -> Result<(), ActorError> {
        let started = Instant::now();
        let result = self.behavior.write().await.init(&self.context).await;
        let elapsed = started.elapsed();

        let Err(error) = result else {
            labels
                .counter_with("plexspaces_actor_init_total", "outcome", "success")
                .increment(1);
            return Ok(());
        };
        self.set_error_message(error.to_string()).await;
        transition(&self.state, labels, ActorState::ActorStateFailed).await;
        labels
            .counter_with("plexspaces_actor_init_total", "outcome", "failure")
            .increment(1);
        labels
            .counter_with(
                "plexspaces_actor_init_errors_total",
                "reason",
                error_kind(&error),
            )
            .increment(1);
        tracing::error!(
            actor_id = %self.id,
            error = %error,
            duration_ms = elapsed.as_millis(),
            "Actor init failed; actor will not start or register"
        );
        Err(error)
    }

    /// Step 3: tells every facet (priority order) that the actor finished initializing.
    async fn notify_facets_init_complete(&self, labels: &ActorLabels) {
        let started = Instant::now();
        let mut facets = self.facets.write().await;
        let errors = facets.call_on_init_complete(&self.id).await;
        let facet_count = facets.get_facet_count();
        drop(facets);

        report_facet_errors(labels, &self.id, "on_init_complete", &errors);
        let elapsed = started.elapsed();
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(actor_id = %self.id, facet_count, duration_ms = elapsed.as_millis(), "Facets initialized");
        }
    }

    /// Step 4: lets the behavior set up state that depends on the attached facets.
    async fn notify_behavior_facets_ready(&self, labels: &ActorLabels) {
        let started = Instant::now();
        let result = self
            .behavior
            .write()
            .await
            .on_facets_ready(&self.context)
            .await;
        let elapsed = started.elapsed();
        match result {
            Ok(()) => {
                if tracing::enabled!(tracing::Level::TRACE) {
                    tracing::trace!(actor_id = %self.id, duration_ms = elapsed.as_millis(), "Actor facets ready");
                }
            }
            Err(error) => {
                labels
                    .counter_with(
                        "plexspaces_actor_facets_ready_errors_total",
                        "reason",
                        error_kind(&error),
                    )
                    .increment(1);
                tracing::warn!(
                    actor_id = %self.id,
                    error = %error,
                    duration_ms = elapsed.as_millis(),
                    "Actor on_facets_ready returned error (non-fatal)"
                );
            }
        }
    }

    /// The message types that may be metric labels in this actor's scope. Actors of one tenant
    /// and namespace share the set; without a registry the actor gets a set of its own.
    async fn message_type_labels(&self) -> Arc<MessageTypeLabels> {
        let registry = self.context.service_locator.actor_registry().await;
        match registry {
            Some(registry) => {
                registry.message_type_labels(&self.context.tenant_id, &self.context.namespace)
            }
            None => Arc::default(),
        }
    }

    /// The handle the loop refreshes the access stamp through, for a virtual actor only. Looked
    /// up once here so the per-message cost is a single atomic store.
    async fn virtual_access_handle(&self) -> Option<AccessHandle> {
        let manager = self.context.service_locator.virtual_actor_manager().await?;
        // tenant-source: the actor's own tenant and namespace.
        let ctx = RequestContext::new_without_auth(
            self.context.tenant_id.clone(),
            self.context.namespace.clone(),
        );
        if !manager.is_virtual(&ctx, &self.id).await {
            return None;
        }
        Some(manager.access_handle(&ctx, &self.id))
    }

    /// Step 6: spawns the message loop and waits until it reports itself running, so the actor
    /// can process messages the moment `start` returns.
    ///
    /// `on_activate` already made the actor `Active`, and nothing else can change its state
    /// before `start` returns (it holds `&mut self`), so the handshake only has to prove the loop
    /// task is alive.
    async fn spawn_message_loop(
        &mut self,
        labels: ActorLabels,
    ) -> Result<JoinHandle<()>, ActorError> {
        let receiver = self.mailbox_receiver.take().ok_or_else(|| {
            ActorError::InvalidState(
                "Mailbox receiver already consumed; an actor instance starts once".to_string(),
            )
        })?;
        let (shutdown_tx, shutdown_rx) = mpsc::channel(1);
        let (done_tx, done_rx) = watch::channel(false);
        let (active_tx, active_rx) = oneshot::channel();
        let cancel = Arc::new(Notify::new());
        let message_types = self.message_type_labels().await;
        let access = self.virtual_access_handle().await;
        let pending_asks = self
            .context
            .service_locator
            .actor_registry()
            .await
            .map(|r| r.pending_asks_handle());

        let message_loop = MessageLoop {
            actor_id: self.id.clone(),
            behavior: self.behavior.clone(),
            context: self.context.clone(),
            state: self.state.clone(),
            diagnostics: self.diagnostics.clone(),
            facets: self.facets.clone(),
            exit_reason: self.exit_reason.clone(),
            mailbox: self.mailbox.clone(),
            receiver,
            shutdown_rx,
            metrics: ActorHotMetrics::new(labels, message_types),
            access,
            teardown: Arc::clone(&self.teardown),
            pending_asks,
        };
        let handle = tokio::spawn(message_loop.run(
            active_tx,
            LoopExitGuard::new(done_tx),
            Arc::clone(&cancel),
        ));
        self.loop_handle = Some(LoopHandle::new(
            handle.abort_handle(),
            shutdown_tx,
            cancel,
            done_rx,
        ));

        active_rx.await.map_err(|_| {
            ActorError::InvalidState(
                "Failed to wait for actor activation; message loop may have exited".to_string(),
            )
        })?;
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(actor_id = %self.id, "Actor active and ready to process messages");
        }
        Ok(handle)
    }
}
