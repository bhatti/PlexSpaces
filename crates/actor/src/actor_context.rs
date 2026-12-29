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

//! The context every actor receives: node, tenant and namespace identity plus on-demand access
//! to node services (registry, tuple space, channels, event bus) through the `ServiceLocator`.
//!
//! - `ActorContext::send_reply` goes through `ActorRegistry::tell`, which covers local mailboxes,
//!   temporary `ask` senders (see `pending_asks`) and remote nodes.
//! - `ActorContext::run` journals a side effect and replays the journaled result after a crash.
//!   The recorder is installed by the durability facet; without it the call just runs.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, PoisonError, RwLock as StdRwLock};

use crate::{ActorId, RequestContext, RequestContextExt, ServiceLocator};
// self_ref uses the lightweight service-traits SpawnedActorRef (no mailbox required).
use plexspaces_proto::common::v1::Message;
use plexspaces_proto::v1::journaling::SideEffectType;
use plexspaces_service_traits::{
    SideEffectError, SideEffectOpError, SideEffectRecorder, SpawnedActorRef,
};
// ObjectRegistry, TupleSpaceProvider, ObjectRegistration live in service-traits.
pub use plexspaces_service_traits::object_registry::{
    DiscoverOptions, HealthStatus as ObjectRegistryHealthStatus, HeartbeatFailureOutcome,
    ObjectRegistration, ObjectRegistry, RegisterResult, StaleObservation,
};
pub use plexspaces_service_traits::TupleSpaceProvider;

// ChannelService is defined in plexspaces-common (the facet crate below the actor crate uses it
// too) and re-exported by plexspaces-service-traits.
pub use plexspaces_service_traits::{ChannelService, MessageStream};

/// Erlang pg-style process groups: named groups of actors for distributed pub/sub.
///
/// Members can subscribe to topics within a group and join more than once (a join count is
/// kept). Local member queries are in-memory; global queries go through the `ObjectRegistry`.
/// A trait, not a proto type: the proto defines only the data (`ProcessGroup`, `GroupMembership`).
// Defined in plexspaces-service-traits so lower crates can use it without depending on actor.
pub use plexspaces_service_traits::ProcessGroupService;

pub use plexspaces_service_traits::{ActorSendError, ActorService};

/// The capability handle every actor method receives: identity (node, tenant, namespace) plus
/// on-demand access to node services through the [`ServiceLocator`].
///
/// It holds only static data, so one context is reused for every message. Per-message data
/// (sender, correlation id) travels in the message itself. Cloning is cheap: the large config
/// and the side-effect recorder are shared.
///
/// # Example
/// ```rust,ignore
/// // Inside an `Actor::handle_message(&mut self, ctx, msg)`:
/// // services are looked up on demand and every getter returns an `Option`.
/// if let Some(registry) = ctx.service_locator.actor_registry().await {
///     // use the registry, for example to look up another actor
/// }
/// if let Some(tuplespace) = ctx.get_tuplespace().await {
///     // use the tuple space
/// }
/// ```
#[derive(Clone)]
pub struct ActorContext {
    /// Id of the node hosting the actor.
    pub node_id: String,
    /// Tenant (isolation boundary); empty when auth is disabled.
    pub tenant_id: String,
    /// Namespace within the tenant.
    pub namespace: String,
    /// Free-form key/value metadata.
    pub metadata: HashMap<String, String>,
    /// Actor configuration (static). Shared, not inline: the proto is ~1.4 KB, almost always unset,
    /// and the context is cloned per child and per facet, so an inline copy cost every actor.
    pub config: Option<Arc<plexspaces_proto::v1::actor::ActorConfig>>,

    /// Gives access to node services on demand (e.g. `get_channel_service()`).
    pub service_locator: Arc<dyn ServiceLocator>,

    /// When true, EXIT signals from linked actors arrive in `handle_exit()` instead of stopping
    /// this actor (Erlang `trap_exit`). Default false.
    pub trap_exit: bool,

    /// Reference to this actor itself; set by the runtime at spawn.
    pub self_ref: Option<SpawnedActorRef>,

    /// Recorder behind [`ActorContext::run`], installed by the durability facet.
    ///
    /// Shared by every clone of the context so installing it on the actor's context is seen
    /// by the handlers that receive clones.
    side_effect_recorder: Arc<StdRwLock<Option<Arc<dyn SideEffectRecorder>>>>,

    /// The actor's own tenant and namespace as a request scope, built once from `tenant_id` and
    /// `namespace` (which are fixed at construction) so a send made as the actor does not build
    /// a new one: each carries a fresh request id and clock read.
    scope: Arc<RequestContext>,
}

impl ActorContext {
    /// Creates a context. Register services in the `service_locator` before spawning actors.
    /// `self_ref` starts empty; the runtime sets it at spawn.
    pub fn new(
        node_id: String,
        tenant_id: String,
        namespace: String,
        service_locator: Arc<dyn ServiceLocator>,
        config: Option<Arc<plexspaces_proto::v1::actor::ActorConfig>>,
    ) -> Self {
        // tenant-source: the actor's own tenant and namespace; a send made as the actor.
        let scope = Arc::new(RequestContext::new_without_auth(tenant_id.clone(), namespace.clone()));
        Self {
            node_id,
            tenant_id,
            namespace,
            metadata: HashMap::new(),
            config,
            service_locator,
            trap_exit: false,
            self_ref: None,
            side_effect_recorder: Arc::new(StdRwLock::new(None)),
            scope,
        }
    }

    /// The actor's own tenant and namespace as a request scope, for operations the actor starts
    /// itself (a reply, a registration). Not a caller's scope: never use it to act for a caller.
    pub(crate) fn scope(&self) -> &RequestContext {
        &self.scope
    }

    /// Installs the recorder that backs [`ActorContext::run`]. The durability facet's recorder
    /// must be installed before the facet attaches so handlers replayed during activation
    /// already receive journaled results.
    pub fn install_side_effect_recorder(&self, recorder: Arc<dyn SideEffectRecorder>) {
        *self
            .side_effect_recorder
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(recorder);
    }

    /// The installed recorder, if any. The runtime reads it to restore the previous recorder
    /// when a durability facet fails to attach, and the WASM host hands it to the guest.
    pub fn side_effect_recorder(&self) -> Option<Arc<dyn SideEffectRecorder>> {
        self.side_effect_recorder
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Marks the message being handled as one that changed the actor's state, so a durable
    /// actor journaling `on_change` keeps it for recovery. Without a recorder it does nothing.
    pub fn mark_changed(&self) {
        if let Some(recorder) = self.side_effect_recorder() {
            recorder.mark_changed();
        }
    }

    /// Removes the installed recorder; later [`ActorContext::run`] calls just run the call.
    pub fn clear_side_effect_recorder(&self) {
        *self
            .side_effect_recorder
            .write()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Runs a side effect (HTTP call, random number, clock read) once, even across crashes.
    ///
    /// - First run: `op` executes and its outcome is journaled before `run` returns.
    /// - Replay after a crash: the journaled outcome is returned and `op` is not run.
    /// - Steps are matched by order within the message, so `name` may repeat. On replay the name
    ///   must match the journaled step, otherwise the handler is non-deterministic
    ///   ([`SideEffectError::Diverged`]).
    /// - Without the durability facet, or with `cache_side_effects` off, `op` just runs.
    ///
    /// The message in flight at a crash is delivered at-least-once; each completed step is
    /// effectively once. A failing `op` returns [`SideEffectError::Failed`] (and replays the same way).
    ///
    /// # Example
    /// ```rust,no_run
    /// # use plexspaces_actor::ActorContext;
    /// # use plexspaces_proto::v1::journaling::SideEffectType;
    /// # async fn handler(ctx: &ActorContext) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    /// let price = ctx
    ///     .run("fetch_price", SideEffectType::SideEffectTypeExternalCall, || async {
    ///         Ok::<_, std::io::Error>(b"42".to_vec())
    ///     })
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn run<F, Fut, E>(
        &self,
        name: &str,
        effect_type: SideEffectType,
        op: F,
    ) -> Result<Vec<u8>, SideEffectError>
    where
        F: FnOnce() -> Fut + Send,
        Fut: Future<Output = Result<Vec<u8>, E>> + Send,
        E: Into<SideEffectOpError>,
    {
        // The future is lazy: a recorder that serves a journaled result drops it unpolled.
        let op = Box::pin(async move { op().await.map_err(Into::into) });
        let recorder = self
            .side_effect_recorder
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match recorder {
            Some(recorder) => recorder.run(name, effect_type, op).await,
            None => op.await.map_err(|e| SideEffectError::Failed {
                name: name.to_string(),
                message: e.to_string(),
            }),
        }
    }

    /// Sets the actor's own reference. The runtime calls this before `init()`, facet hooks and
    /// message handling so `ctx.actor_id()` always works.
    pub fn with_self_ref(mut self, self_ref: SpawnedActorRef) -> Self {
        self.self_ref = Some(self_ref);
        self
    }

    /// Sets `trap_exit` (Erlang `process_flag(trap_exit, true)`): when true, EXIT signals from
    /// linked actors are delivered to `handle_exit()` instead of stopping this actor.
    pub fn set_trap_exit(&mut self, trap: bool) {
        self.trap_exit = trap;
    }

    /// Whether EXIT signals from linked actors arrive as messages (see [`set_trap_exit`](Self::set_trap_exit)).
    pub fn is_trapping_exits(&self) -> bool {
        self.trap_exit
    }

    /// This actor's own reference, if the runtime has set it.
    pub fn self_ref(&self) -> Option<&SpawnedActorRef> {
        self.self_ref.as_ref()
    }

    /// This actor's typed ID.
    ///
    /// # Panics
    /// If called before the runtime set `self_ref` (a runtime bug, not a user error).
    pub fn actor_id(&self) -> &ActorId {
        self.self_ref
            .as_ref()
            .expect("ActorContext self_ref must be set before message handling")
            .id()
    }

    /// Sends `reply_message` back to `sender_id`, the actor that sent the original message.
    ///
    /// Goes through `ActorRegistry::tell`, so it works for local actors, remote actors and the
    /// temporary senders `ask` creates. `correlation_id` (from the request) lets the caller match
    /// the reply to its question. `target_actor_id` is this actor (`ctx.actor_id()`).
    pub async fn send_reply(
        &self,
        correlation_id: Option<&str>,
        sender_id: &str,
        target_actor_id: ActorId,
        reply_message: Message,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.deliver_reply(
            false,
            correlation_id,
            sender_id,
            target_actor_id,
            reply_message,
        )
        .await
    }

    /// [`send_reply`](Self::send_reply) for the runtime's own control replies (`__PONG__`),
    /// which the public path refuses.
    pub(crate) async fn send_ctrl_reply(
        &self,
        correlation_id: Option<&str>,
        sender_id: &str,
        target_actor_id: ActorId,
        reply_message: Message,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.deliver_reply(
            true,
            correlation_id,
            sender_id,
            target_actor_id,
            reply_message,
        )
        .await
    }

    async fn deliver_reply(
        &self,
        framework: bool,
        correlation_id: Option<&str>,
        sender_id: &str,
        target_actor_id: ActorId,
        mut reply_message: Message,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        reply_message.receiver_id = sender_id.to_string();
        reply_message.sender_id = target_actor_id.to_string();
        if let Some(corr_id) = correlation_id {
            reply_message.correlation_id = corr_id.to_string();
        }
        crate::actor_ref::mark_id(&mut reply_message.id, "res-");

        let registry = self
            .service_locator
            .actor_registry()
            .await
            .ok_or_else(|| "ActorRegistry not available in ServiceLocator".to_string())?;

        let target = ActorId::from_canonical(sender_id)
            .map_err(|e| format!("Invalid sender_id '{}': {}", sender_id, e))?;
        // Unrestricted on purpose: a reply goes to the caller that already addressed us, and the
        // origin refuses a forged `sender_id` outside the sender's grant (see actor_visibility).
        let ctx = self.scope();

        let sent = if framework {
            registry.tell_framework(ctx, &target, reply_message).await
        } else {
            registry.tell(ctx, &target, reply_message).await
        };
        sent.map_err(|e| format!("ActorRegistry::tell() failed in send_reply: {}", e).into())
    }

    /// The node's [`ActorService`] (spawn and send to actors, local or remote), if registered.
    pub async fn get_actor_service(&self) -> Option<Arc<dyn ActorService>> {
        self.service_locator.get_actor_service().await
    }

    /// The node's [`ChannelService`], if the node registered one.
    pub async fn get_channel_service(&self) -> Option<Arc<dyn ChannelService>> {
        self.service_locator.get_channel_service().await
    }

    /// The node's typed event bus, for publishing and subscribing to events.
    pub fn event_bus(&self) -> Arc<plexspaces_common::event_bus::EventBus> {
        self.service_locator.event_bus()
    }

    /// The tuple space for this actor's tenant and namespace; `None` if the node has no tuple space factory.
    pub async fn get_tuplespace(&self) -> Option<Arc<dyn TupleSpaceProvider>> {
        let factory = self.service_locator.get_tuplespace_factory().await?;
        Some(factory.space(&self.tenant_id, &self.namespace))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_service_traits::{SideEffectClaim, SideEffectStep};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Mutex;

    const CALL: SideEffectType = SideEffectType::SideEffectTypeExternalCall;

    /// The context lives in every actor and is cloned per facet, so growth shows up in the
    /// per-actor footprint; the config proto must stay behind its `Arc`.
    const MAX_CONTEXT_BYTES: usize = 400;

    #[test]
    fn the_context_stays_small() {
        let size = std::mem::size_of::<ActorContext>();
        // Every idle actor holds one; large config lives behind an Arc, so growth is a regression.
        assert!(
            size <= MAX_CONTEXT_BYTES,
            "ActorContext grew to {size} bytes"
        );
    }

    #[test]
    fn a_cloned_context_shares_its_config() {
        let service_locator: Arc<dyn ServiceLocator> =
            Arc::new(crate::TestServiceLocatorStub::new());
        let config = Arc::new(plexspaces_proto::v1::actor::ActorConfig::default());
        let original = ActorContext::new(
            "node".to_string(),
            "tenant".to_string(),
            "ns".to_string(),
            service_locator,
            Some(Arc::clone(&config)),
        );
        let copy = original.clone();
        assert!(Arc::ptr_eq(
            original.config.as_ref().expect("config"),
            copy.config.as_ref().expect("config")
        ));
    }

    fn context() -> ActorContext {
        let service_locator: Arc<dyn ServiceLocator> =
            Arc::new(crate::TestServiceLocatorStub::new());
        ActorContext::new(
            "node".to_string(),
            "tenant".to_string(),
            "ns".to_string(),
            service_locator,
            None,
        )
    }

    /// Recorder that serves a fixed journaled value and never polls the operation, like a
    /// durable recorder does on replay.
    struct ReplayingRecorder {
        names: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl SideEffectRecorder for ReplayingRecorder {
        async fn claim(&self, name: &str) -> Result<SideEffectClaim, SideEffectError> {
            self.names.lock().unwrap().push(name.to_string());
            Ok(SideEffectClaim::Replayed(Ok(b"journaled".to_vec())))
        }

        async fn record(
            &self,
            _step: SideEffectStep,
            _name: &str,
            _effect_type: SideEffectType,
            _outcome: Result<Vec<u8>, String>,
        ) -> Result<(), SideEffectError> {
            unreachable!("a replayed step is never recorded")
        }
    }

    #[tokio::test]
    async fn without_a_recorder_the_operation_just_runs() {
        let ctx = context();

        let result = ctx
            .run("call", CALL, || async {
                Ok::<_, std::io::Error>(b"live".to_vec())
            })
            .await
            .unwrap();

        assert_eq!(result, b"live");
    }

    #[tokio::test]
    async fn without_a_recorder_a_failing_operation_reports_the_step_name() {
        let ctx = context();

        let err = ctx
            .run("call", CALL, || async {
                Err::<Vec<u8>, _>(std::io::Error::other("refused"))
            })
            .await
            .unwrap_err();

        assert!(
            matches!(&err, SideEffectError::Failed { name, message } if name == "call" && message == "refused"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn an_installed_recorder_decides_whether_the_operation_runs() {
        let ctx = context();
        let recorder = Arc::new(ReplayingRecorder {
            names: Mutex::new(Vec::new()),
        });
        // Handlers receive clones of the context; installing on the original reaches them.
        let handler_view = ctx.clone();
        ctx.install_side_effect_recorder(recorder.clone());
        let runs = Arc::new(AtomicU32::new(0));
        let counted = Arc::clone(&runs);

        let result = handler_view
            .run("call", CALL, move || async move {
                counted.fetch_add(1, Ordering::SeqCst);
                Ok::<_, std::io::Error>(b"live".to_vec())
            })
            .await
            .unwrap();

        assert_eq!(result, b"journaled");
        assert_eq!(
            runs.load(Ordering::SeqCst),
            0,
            "the recorder served the journaled value"
        );
        assert_eq!(*recorder.names.lock().unwrap(), ["call"]);
    }

    #[tokio::test]
    async fn mark_changed_reaches_the_installed_recorder_and_is_harmless_without_one() {
        struct Counting(std::sync::atomic::AtomicU32);

        #[async_trait::async_trait]
        impl SideEffectRecorder for Counting {
            async fn claim(&self, _name: &str) -> Result<SideEffectClaim, SideEffectError> {
                unreachable!("no step runs in this test")
            }

            async fn record(
                &self,
                _step: SideEffectStep,
                _name: &str,
                _effect_type: SideEffectType,
                _outcome: Result<Vec<u8>, String>,
            ) -> Result<(), SideEffectError> {
                unreachable!("no step runs in this test")
            }

            fn mark_changed(&self) {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }

        let ctx = context();
        ctx.mark_changed();
        let recorder = Arc::new(Counting(Default::default()));
        ctx.install_side_effect_recorder(recorder.clone());
        ctx.mark_changed();
        assert_eq!(recorder.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn clearing_the_recorder_restores_plain_execution() {
        let ctx = context();
        ctx.install_side_effect_recorder(Arc::new(ReplayingRecorder {
            names: Mutex::new(Vec::new()),
        }));
        ctx.clear_side_effect_recorder();

        let result = ctx
            .run("call", CALL, || async {
                Ok::<_, std::io::Error>(b"live".to_vec())
            })
            .await
            .unwrap();

        assert_eq!(result, b"live");
    }
}
