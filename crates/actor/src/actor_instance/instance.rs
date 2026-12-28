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

//! The [`ActorInstance`] container: its fields, constructor, builders and accessors.
//!
//! Behavior is split by concern across sibling modules, each adding an `impl ActorInstance`
//! block: `startup`, `shutdown`, `lifecycle`, `facets`.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use plexspaces_channel::mailbox::{Mailbox, MailboxReceiver};
use plexspaces_facet::FacetContainer;
use plexspaces_proto::common::v1::Message;
use tokio::sync::RwLock;

use super::state::{ActorDiagnostics, ActorRuntimeHandle, LoopHandle, Teardown};
use super::ActorState;
use crate::actor_registry::ActorRegistrationParams;
use crate::resource::{
    ActorHealth, ActorHealthExt, ResourceContract, ResourceContractExt, ResourceProfile,
    ResourceUsage,
};
use crate::{Actor as ActorTrait, ActorContext, ActorError, ActorId, ExitReason};

/// Time without a message after which an actor is reported as stuck.
const STUCK_THRESHOLD: std::time::Duration = std::time::Duration::from_secs(30);

/// Runtime container of one actor: identity, lifecycle state, behavior, mailbox, facets and the
/// handle to its message loop.
///
/// Every heavy part lives behind an `Arc` (shared with the message loop and the registry
/// handle) or a box, so the struct itself stays a small value; a size test guards that.
///
/// `behavior` is `Arc<RwLock<Box<dyn Actor>>>` on purpose: the box lets `become`/`unbecome`
/// swap the implementation in place under the lock, the `Arc` lets the loop, the durability
/// adapters and the shutdown path share it, and factories hand over a `Box<dyn Actor>` that
/// cannot be unsized into an `Arc<RwLock<dyn Actor>>` after the fact.
pub struct ActorInstance {
    /// Canonical identity, shared with the message loop and the registry handle.
    pub(super) id: Arc<ActorId>,
    pub(super) state: Arc<RwLock<ActorState>>,
    pub(super) behavior: Arc<RwLock<Box<dyn ActorTrait>>>,
    /// Previous behaviors for `become`/`unbecome`. Only touched in short synchronous sections,
    /// so a std mutex saves the allocation an async `Arc<RwLock<_>>` would need.
    pub(super) behavior_stack: Mutex<Vec<Box<dyn ActorTrait>>>,
    /// Sender side of the mailbox (enqueue, stats, shutdown).
    pub(super) mailbox: Arc<Mailbox>,
    /// Consumer side of the mailbox; taken by `start()` for the message loop.
    pub(super) mailbox_receiver: Option<MailboxReceiver>,
    pub(super) context: Arc<ActorContext>,
    /// Control surface of the running message loop; `None` until `start()` succeeds.
    pub(super) loop_handle: Option<LoopHandle>,
    pub(super) resource_profile: ResourceProfile,
    /// Boxed: most actors declare no contract.
    pub(super) resource_contract: Option<Box<ResourceContract>>,
    /// Resource usage, failure message and last-activity time behind one allocation.
    pub(super) diagnostics: Arc<ActorDiagnostics>,
    /// Exit reason when the actor terminates. Kept separate because
    /// `actor_factory_impl::watch_actor_termination` holds a direct `Arc` to it.
    pub(super) exit_reason: Arc<RwLock<Option<ExitReason>>>,
    /// Dynamically attached facets.
    pub(super) facets: Arc<RwLock<FacetContainer>>,
    /// Completion of the actor's one teardown, shared with every handle that can start it.
    pub(super) teardown: Arc<Teardown>,
}

impl ActorInstance {
    /// Creates an actor in the `Creating` state.
    ///
    /// The context is the actor's final one: it carries the node, tenant, namespace, actor
    /// config and the service locator, and `new` points its `self_ref` at `id`.
    ///
    /// # Arguments
    /// * `id` - Actor identifier (with the id of the node that hosts the actor)
    /// * `behavior` - Actor behavior implementation
    /// * `mailbox_pair` - Mailbox sender and receiver for message delivery
    /// * `context` - The actor's context
    pub fn new(
        id: ActorId,
        behavior: Box<dyn crate::Actor>,
        mailbox_pair: (Mailbox, MailboxReceiver),
        mut context: ActorContext,
    ) -> Self {
        let (mailbox, mailbox_receiver) = mailbox_pair;
        context.self_ref = Some(crate::SpawnedActorRef { id: id.clone() });

        Self {
            id: Arc::new(id),
            state: Arc::new(RwLock::new(ActorState::ActorStateCreating)),
            behavior: Arc::new(RwLock::new(behavior)),
            behavior_stack: Mutex::new(Vec::new()),
            mailbox: Arc::new(mailbox),
            mailbox_receiver: Some(mailbox_receiver),
            context: Arc::new(context),
            loop_handle: None,
            resource_profile: ResourceProfile::ResourceProfileBalanced,
            resource_contract: None,
            diagnostics: Arc::new(ActorDiagnostics::new()),
            exit_reason: Arc::new(RwLock::new(None)),
            facets: Arc::new(RwLock::new(FacetContainer::new())),
            teardown: Arc::new(Teardown::new()),
        }
    }

    /// Adopts an actor built elsewhere into a node's scope: replaces its node-qualified id and
    /// its context (resolved tenant/namespace and the adopting factory's locator). Only valid
    /// before `start()`; facets must be attached afterwards because they read both.
    pub(crate) fn rebind(mut self, id: ActorId, mut context: ActorContext) -> Self {
        context.self_ref = Some(crate::SpawnedActorRef { id: id.clone() });
        self.id = Arc::new(id);
        self.context = Arc::new(context);
        self
    }

    /// The actor context.
    pub fn context(&self) -> &Arc<ActorContext> {
        &self.context
    }

    /// Shared exit reason, set when the actor terminates (read by `watch_actor_termination`).
    pub fn exit_reason(&self) -> Arc<RwLock<Option<ExitReason>>> {
        self.exit_reason.clone()
    }

    /// Sets the resource profile used for placement and scheduling.
    pub fn with_resource_profile(mut self, profile: ResourceProfile) -> Self {
        self.resource_profile = profile;
        self
    }

    /// Sets the resource contract checked by [`validate_resources`](Self::validate_resources).
    pub fn with_resource_contract(mut self, contract: ResourceContract) -> Self {
        self.resource_contract = Some(Box::new(contract));
        self
    }

    /// Current resource usage.
    pub async fn resource_usage(&self) -> ResourceUsage {
        self.diagnostics.locked.read().await.resource_usage.clone()
    }

    /// Health derived from the time since the last processed message.
    pub async fn health(&self) -> ActorHealth {
        self.health_at(Instant::now())
    }

    /// Health as of `now`.
    pub(super) fn health_at(&self, now: Instant) -> ActorHealth {
        <ActorHealth as ActorHealthExt>::check_stuck(
            self.diagnostics.since_last_message_at(now),
            STUCK_THRESHOLD,
        )
    }

    /// Validates current resource usage against the contract, if one is set.
    pub async fn validate_resources(&self) -> Result<(), crate::resource::ResourceViolation> {
        if let Some(contract) = &self.resource_contract {
            let state = self.diagnostics.locked.read().await;
            contract.validate_usage(&state.resource_usage)?;
        }
        Ok(())
    }

    /// The actor's ID.
    pub fn id(&self) -> &ActorId {
        &self.id
    }

    /// The current lifecycle state.
    pub async fn state(&self) -> ActorState {
        self.state.read().await.clone()
    }

    /// The actor's mailbox (for `ActorRef` creation).
    pub fn mailbox(&self) -> &Arc<Mailbox> {
        &self.mailbox
    }

    /// The failure message of an actor in the `Failed` state; empty otherwise.
    pub async fn error_message(&self) -> String {
        self.diagnostics.locked.read().await.error_message.clone()
    }

    /// The actor's behavior (for testing and debugging).
    pub fn behavior(&self) -> &Arc<RwLock<Box<dyn ActorTrait>>> {
        &self.behavior
    }

    /// Records the failure message shown while the actor is `Failed`.
    pub(super) async fn set_error_message(&self, message: String) {
        self.diagnostics.locked.write().await.error_message = message;
    }

    /// Enqueues `message` in this actor's mailbox.
    pub async fn send(&self, message: Message) -> Result<(), ActorError> {
        self.mailbox
            .enqueue(message)
            .await
            .map_err(|e| ActorError::MailboxError(e.to_string()))
    }

    /// Handle over the parts of the actor needed to observe and stop it.
    pub(super) fn runtime_handle(&self) -> ActorRuntimeHandle {
        ActorRuntimeHandle {
            id: Arc::clone(&self.id),
            state: Arc::clone(&self.state),
            behavior: Arc::clone(&self.behavior),
            mailbox: Arc::clone(&self.mailbox),
            context: Arc::clone(&self.context),
            loop_handle: self.loop_handle.clone(),
            facets: Arc::clone(&self.facets),
            teardown: Arc::clone(&self.teardown),
        }
    }

    /// Registers this started actor in the `ActorRegistry`.
    ///
    /// Call only after `start()` succeeded, so the registered sender carries a runtime handle
    /// with the live message loop attached.
    ///
    /// # Errors
    /// The registry refuses a new actor over the tenant's cap (`LimitReached`). The actor is
    /// stopped here, so no caller can leave a refused actor running.
    pub async fn register_started(
        &self,
        registry: &Arc<crate::ActorRegistry>,
        visibility: plexspaces_proto::actor::v1::ActorVisibility,
    ) -> Result<(), crate::ActorRegistryError> {
        use crate::{ActorRef, MessageSender, RequestContext, RequestContextExt};

        // tenant-source: the actor's own tenant and namespace; it registers itself.
        let ctx = RequestContext::new_without_auth(
            self.context.tenant_id.clone(),
            self.context.namespace.clone(),
        );
        let actor_ref = ActorRef::local(
            ActorId::clone(&self.id),
            self.context.tenant_id.clone(),
            self.context.namespace.clone(),
            self.mailbox.clone(),
            Arc::clone(registry),
            visibility,
        );
        let behavior_kind = self.behavior.read().await.behavior_kind();

        // The registry indexes by the declared actor type of the canonical identity; the runtime
        // behavior kind (GenServer, Workflow, ...) is a separate attribute.
        // A reactivated virtual actor re-attaches its facets, so it re-declares its roles too.
        let registered = registry
            .register_actor_requiring(
                &ctx,
                ActorRegistrationParams {
                    actor_id: ActorId::clone(&self.id),
                    sender: Arc::new(actor_ref) as Arc<dyn MessageSender>,
                    actor_type: self.id.actor_type().to_string(),
                    config: self.context.config.as_deref().cloned(),
                    instance: Some(Arc::new(self.runtime_handle())),
                    behavior_kind: Some(behavior_kind),
                },
                self.required_roles().await,
            )
            .await;
        if registered.is_err() {
            self.runtime_handle().shutdown().await;
        }
        registered
    }

    /// The roles of the `rbac` facet, when the actor has one.
    async fn required_roles(&self) -> Option<Arc<[String]>> {
        let facet = self.facets.read().await.get_facet(plexspaces_facet::RBAC_FACET_TYPE)?;
        let facet = facet.read().await;
        let rbac = facet.as_any().downcast_ref::<plexspaces_facet::RbacFacet>()?;
        Some(Arc::clone(rbac.roles()))
    }

    /// Locks the behavior stack, tolerating poisoning (the stack holds no invariant a panic
    /// could break).
    pub(super) fn behavior_stack(&self) -> std::sync::MutexGuard<'_, Vec<Box<dyn ActorTrait>>> {
        self.behavior_stack
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}
