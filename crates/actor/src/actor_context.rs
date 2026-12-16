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

//! Enhanced ActorContext with service access
//!
//! ## Purpose
//! Provides actors with access to all system services they need:
//! - `ActorRegistry`: dispatch messages (local + virtual activation + remote via ActorService gRPC)
//! - `ObjectRegistry`: service discovery
//! - `TupleSpaceProvider`: coordination
//!
//! ## Durable side effects
//! `ActorContext::run` journals an external call when it first runs and returns the journaled
//! result when the message is replayed after a crash. The recorder behind it is installed by
//! the durability facet; actors without that facet simply run the call.
//!
//! ## send_reply routing
//! `ActorContext::send_reply` routes through `ActorRegistry::tell`, which handles:
//! - Local delivery (mailbox) and temporary-sender reply routing (PendingAsks oneshot channels)
//! - Remote delivery (delegates to ActorService gRPC)
//! - Virtual actor activation on first message

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, PoisonError, RwLock as StdRwLock};

use crate::{ActorId, RequestContext, RequestContextExt, ServiceLocator};
// self_ref uses the lightweight service-traits SpawnedActorRef (no mailbox required).
use plexspaces_proto::common::v1::Message;
use plexspaces_proto::v1::journaling::SideEffectType;
use plexspaces_service_traits::{SpawnedActorRef, SideEffectError, SideEffectOpError, SideEffectRecorder};
// ObjectRegistry, TupleSpaceProvider, ObjectRegistration live in service-traits.
pub use plexspaces_service_traits::object_registry::{
    DiscoverOptions, HealthStatus as ObjectRegistryHealthStatus, HeartbeatFailureOutcome,
    ObjectRegistration, ObjectRegistry, RegisterResult, StaleObservation,
};
pub use plexspaces_service_traits::TupleSpaceProvider;

// ChannelService is defined in plexspaces-common (the facet crate below the actor crate uses it
// too) and re-exported by plexspaces-service-traits.
pub use plexspaces_service_traits::{ChannelService, MessageStream};

/// Trait for process group operations (Erlang pg/pg2-style pub/sub)
///
/// ## Purpose
/// Provides unified interface for distributed pub/sub and broadcast messaging.
/// This is a Rust trait (not in proto), following proto-first principle.
///
/// ## Proto-First Principle
/// - Proto defines: ProcessGroup, GroupMembership, PublishToGroupRequest (structs)
/// - Rust defines: ProcessGroupService trait (implementation detail, flexible)
///
/// ## Design (Industry Standard - Erlang pg/pg2)
/// Process groups provide distributed pub/sub with:
/// - **Named Groups**: Actors join named groups for coordination
/// - **Topic Filtering**: Actors subscribe to specific topics within groups
/// - **Multiple Joins**: Actors can join same group multiple times (join_count tracked)
/// - **Local vs Global**: Fast local member queries, distributed global queries
///
/// ## State Management
/// Uses ObjectRegistry (OBJECT_TYPE_PROCESS_GROUP) for distributed state:
/// - Each node maintains local membership view
/// - ObjectRegistry provides distributed coordination (shared DB, etc.)
/// - Local operations (get_local_members) are fast (no network)
/// - Global operations may require coordination
// ProcessGroupService is defined in plexspaces-service-traits to break the
// actor → journaling → mailbox → channel → actor cycle.
pub use plexspaces_service_traits::ProcessGroupService;

// ActorService is re-exported from plexspaces-service-traits.
// The canonical definition lives there so that plexspaces-journaling can depend
// on it without pulling in the full plexspaces-actor crate.
pub use plexspaces_service_traits::{ActorSendError, ActorService};

/// Enhanced ActorContext with service locator access
///
/// ## Purpose
/// Provides actors with access to system services via ServiceLocator.
/// This is the unified context passed to all actor methods.
///
/// ## Design (Akka-Inspired)
/// Following Akka's pattern where ActorContext provides access to ActorSystem (service locator):
/// - Proto defines structure (Actor message)
/// - Rust defines behavior (ActorBehavior trait - hidden from users)
/// - Context provides ServiceLocator for on-demand service access
/// - Users create Actor directly via ActorBuilder
///
/// ## Example
/// ```rust,ignore
/// impl ActorBehavior for MyActor {
///     async fn handle_message(&mut self, ctx: &ActorContext) -> Result<(), BehaviorError> {
///         // Get services via ServiceLocator (on-demand)
///         let actor_service: Arc<dyn ActorService> = ctx.service_locator
///             .actor_registry()
///             .await
///             .ok_or("ActorService not registered")?;
///         
///         // Spawn remote actor
///         let remote = actor_service
///             .spawn_actor("worker@node2", "Worker", vec![])
///             .await?;
///
///         // Get tuplespace
///         let tuplespace: Arc<dyn TupleSpaceProvider> = ctx.get_tuplespace().await?;
///         tuplespace.write(tuple).await?;
///
///         Ok(())
///     }
/// }
/// ```
/// Actor context - static, reusable context for actors
///
/// - **Static**: No transient fields (actor_id, sender_id, correlation_id moved out)
/// - **Reusable**: Can be reused across multiple message processing calls
/// - **Message-specific data**: Now in Envelope (sender_id, correlation_id, target_id/actor_id)
#[derive(Clone)]
pub struct ActorContext {
    /// Reference to the node for distribution (static, set once)
    pub node_id: String,
    /// Tenant ID for multi-tenancy (static, set once)
    /// Empty string if auth is disabled
    pub tenant_id: String,
    /// Namespace for isolation (static, set once)
    pub namespace: String,
    /// Metadata (static)
    pub metadata: HashMap<String, String>,
    /// Actor configuration (static). Shared, not inline: the proto is ~1.4 KB, almost always unset,
    /// and the context is cloned per child and per facet, so an inline copy cost every actor.
    pub config: Option<Arc<plexspaces_proto::v1::actor::ActorConfig>>,

    /// Service locator for accessing system services (Akka-style)
    /// Actors can get services on-demand through the typed getters of the locator (e.g. `get_channel_service()`)
    pub service_locator: Arc<dyn ServiceLocator>,

    /// Trap exit flag (Erlang process_flag(trap_exit, true))
    ///
    /// ## Purpose
    /// When true, EXIT signals from linked actors are delivered as messages
    /// to handle_exit() instead of causing this actor to die.
    ///
    /// ## Default
    /// false - linked actor death causes this actor to die (Erlang default)
    pub trap_exit: bool,

    /// Self reference (set after actor is spawned)
    ///
    /// ## Purpose
    /// Provides actors with a reference to themselves for:
    /// - Sending messages to self
    /// - Linking/monitoring other actors
    /// - Getting actor ID
    pub self_ref: Option<SpawnedActorRef>,

    /// Recorder behind [`ActorContext::run`], installed by the durability facet.
    ///
    /// Shared by every clone of the context so installing it on the actor's context is seen
    /// by the handlers that receive clones.
    side_effect_recorder: Arc<StdRwLock<Option<Arc<dyn SideEffectRecorder>>>>,
}

impl ActorContext {
    /// Create a new ActorContext with ServiceLocator
    ///
    /// ## Purpose
    /// Creates a context with ServiceLocator for on-demand service access.
    /// Services should be registered in ServiceLocator before creating actors.
    ///
    /// ## Arguments
    /// * `node_id` - Node identifier
    /// * `namespace` - Namespace for isolation
    /// * `service_locator` - Service locator for accessing system services
    /// * `config` - Optional actor configuration
    ///
    /// ## Note
    /// Actor ID is no longer stored in context. Actors should get their ID from:
    /// - `Envelope.target_id` when handling messages
    /// - `Actor.id` field for operations outside message handling
    pub fn new(
        node_id: String,
        tenant_id: String,
        namespace: String,
        service_locator: Arc<dyn ServiceLocator>,
        config: Option<Arc<plexspaces_proto::v1::actor::ActorConfig>>,
    ) -> Self {
        Self {
            node_id,
            tenant_id,
            namespace,
            metadata: HashMap::new(),
            config,
            service_locator,
            trap_exit: false, // Default: linked actor death causes this actor to die
            self_ref: None,   // Set after actor is spawned
            side_effect_recorder: Arc::new(StdRwLock::new(None)),
        }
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

    /// Removes the installed recorder; later [`ActorContext::run`] calls just run the call.
    pub fn clear_side_effect_recorder(&self) {
        *self
            .side_effect_recorder
            .write()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Runs a side effect (HTTP call, random number, clock read) exactly once across crashes.
    ///
    /// ## Semantics
    /// - First run: `op` executes and its outcome is journaled before `run` returns.
    /// - Replay after a crash: the journaled outcome is returned and `op` is not run.
    /// - Steps are identified by their order within the message, so `name` may repeat; on
    ///   replay the name must match the journaled step or the handler is reported as
    ///   non-deterministic ([`SideEffectError::Diverged`]).
    /// - Without the durability facet, or with `cache_side_effects` disabled, `op` simply runs.
    ///
    /// Delivery is at-least-once for the message that was in flight at a crash and
    /// effectively-once for each step that completed before it.
    ///
    /// ## Errors
    /// [`SideEffectError::Failed`] when `op` fails (the failure is journaled and returned the
    /// same way on replay); other variants for journaling failures and replay divergence.
    ///
    /// ## Example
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

    /// Attach the actor's own reference to the context before runtime startup.
    ///
    /// The runtime must set this before `init()`, facet lifecycle hooks, or message
    /// handling run so `ctx.actor_id()` and `ctx.self_ref()` are always available.
    pub fn with_self_ref(mut self, self_ref: SpawnedActorRef) -> Self {
        self.self_ref = Some(self_ref);
        self
    }

    /// Set trap_exit flag
    ///
    /// ## Erlang Equivalent
    /// process_flag(trap_exit, true)
    ///
    /// ## Effect
    /// When true, EXIT signals from linked actors are delivered as
    /// messages to handle_exit() instead of causing this actor to die.
    pub fn set_trap_exit(&mut self, trap: bool) {
        self.trap_exit = trap;
    }

    /// Check if trapping exits
    pub fn is_trapping_exits(&self) -> bool {
        self.trap_exit
    }

    /// Get self SpawnedActorRef
    pub fn self_ref(&self) -> Option<&SpawnedActorRef> {
        self.self_ref.as_ref()
    }

    /// Get this actor's canonical typed ID.
    ///
    /// ## Purpose
    /// Keeps runtime code and generated SDK handlers on structured `ActorId`
    /// instead of reparsing `receiver_id` strings from individual messages.
    ///
    /// ## Panics
    /// Panics if called before the actor's self reference has been set during spawn.
    /// That indicates a runtime initialization bug.
    pub fn actor_id(&self) -> &ActorId {
        self.self_ref
            .as_ref()
            .expect("ActorContext self_ref must be set before message handling")
            .id()
    }

    /// Send a reply message to the sender of the original message.
    ///
    /// Routes through `ActorRegistry::tell()` so virtual actor activation and uniform
    /// routing apply. The registry dispatches locally (mailbox + PendingAsks oneshot channel
    /// for temporary-sender replies) or remotely (via ActorService gRPC) as needed.
    ///
    /// ## Arguments
    /// * `correlation_id` - Correlation ID from the original message (optional)
    /// * `sender_id` - ID of the actor that sent the original message (reply destination)
    /// * `target_actor_id` - Typed ID of the actor sending the reply (usually `ctx.actor_id()`)
    /// * `reply_message` - The reply message to send
    pub async fn send_reply(
        &self,
        correlation_id: Option<&str>,
        sender_id: &str,
        target_actor_id: ActorId,
        reply_message: Message,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.deliver_reply(false, correlation_id, sender_id, target_actor_id, reply_message).await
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
        self.deliver_reply(true, correlation_id, sender_id, target_actor_id, reply_message).await
    }

    async fn deliver_reply(
        &self,
        framework: bool,
        correlation_id: Option<&str>,
        sender_id: &str,
        target_actor_id: ActorId,
        mut reply_message: Message,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        // Set routing fields
        reply_message.receiver_id = sender_id.to_string();
        reply_message.sender_id = target_actor_id.to_string();
        if let Some(corr_id) = correlation_id {
            reply_message.correlation_id = corr_id.to_string();
        }
        if reply_message.id.is_empty() {
            use ulid::Ulid;
            reply_message.id = format!("res-{}", Ulid::new());
        } else if !reply_message.id.starts_with("res-") && !reply_message.id.starts_with("req-") {
            reply_message.id = format!("res-{}", reply_message.id);
        }

        let registry = self
            .service_locator
            .actor_registry()
            .await
            .ok_or_else(|| "ActorRegistry not available in ServiceLocator".to_string())?;

        let target = ActorId::from_canonical(sender_id)
            .map_err(|e| format!("Invalid sender_id '{}': {}", sender_id, e))?;
        // tenant-source: the actor's own tenant and namespace; the reply is sent as the actor.
        // Unrestricted on purpose: a reply goes to the caller that already addressed us, and the
        // origin refuses a forged `sender_id` outside the sender's grant (see actor_visibility).
        let ctx = RequestContext::new_without_auth(self.tenant_id.clone(), self.namespace.clone());

        let sent = if framework {
            registry.tell_framework(&ctx, &target, reply_message).await
        } else {
            registry.tell(&ctx, &target, reply_message).await
        };
        sent.map_err(|e| format!("ActorRegistry::tell() failed in send_reply: {}", e).into())
    }

    /// Get ActorService from ServiceLocator
    ///
    /// ## Returns
    /// `Some(Arc<dyn ActorService>)` if registered, `None` otherwise
    ///
    /// ## Implementation
    /// Uses ServiceLocator's trait-based storage to retrieve ActorService.
    /// Node registers ActorServiceImpl both as concrete type and as trait object,
    /// allowing this method to work without circular dependencies.
    pub async fn get_actor_service(&self) -> Option<Arc<dyn ActorService>> {
        // ServiceLocator stores it as Arc<dyn ActorService + Send + Sync>
        // Since ActorService already has Send + Sync bounds, this is equivalent
        self.service_locator.get_actor_service().await
    }

    /// Get ChannelService from ServiceLocator
    ///
    /// ## Returns
    /// `Some(Arc<dyn ChannelService>)` if registered, `None` otherwise
    ///
    /// ## Note
    /// Reads the locator's typed channel-service slot, which node startup fills.
    pub async fn get_channel_service(&self) -> Option<Arc<dyn ChannelService>> {
        self.service_locator.get_channel_service().await
    }

    /// The node's typed event bus, for publishing and subscribing to events.
    pub fn event_bus(&self) -> Arc<plexspaces_common::event_bus::EventBus> {
        self.service_locator.event_bus()
    }

    /// Get the tuple space for this actor's tenant and namespace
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
        assert!(size <= MAX_CONTEXT_BYTES, "ActorContext grew to {size} bytes");
    }

    #[test]
    fn a_cloned_context_shares_its_config() {
        let service_locator: Arc<dyn ServiceLocator> = Arc::new(crate::TestServiceLocatorStub::new());
        let config = Arc::new(plexspaces_proto::v1::actor::ActorConfig::default());
        let original = ActorContext::new(
            "node".to_string(),
            "tenant".to_string(),
            "ns".to_string(),
            service_locator,
            Some(Arc::clone(&config)),
        );
        let copy = original.clone();
        assert!(Arc::ptr_eq(original.config.as_ref().expect("config"), copy.config.as_ref().expect("config")));
    }

    fn context() -> ActorContext {
        let service_locator: Arc<dyn ServiceLocator> = Arc::new(crate::TestServiceLocatorStub::new());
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
            .run("call", CALL, || async { Ok::<_, std::io::Error>(b"live".to_vec()) })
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
        let recorder = Arc::new(ReplayingRecorder { names: Mutex::new(Vec::new()) });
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
        assert_eq!(runs.load(Ordering::SeqCst), 0, "the recorder served the journaled value");
        assert_eq!(*recorder.names.lock().unwrap(), ["call"]);
    }

    #[tokio::test]
    async fn clearing_the_recorder_restores_plain_execution() {
        let ctx = context();
        ctx.install_side_effect_recorder(Arc::new(ReplayingRecorder { names: Mutex::new(Vec::new()) }));
        ctx.clear_side_effect_recorder();

        let result = ctx
            .run("call", CALL, || async { Ok::<_, std::io::Error>(b"live".to_vec()) })
            .await
            .unwrap();

        assert_eq!(result, b"live");
    }
}
