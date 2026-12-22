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

//! Fixtures shared by the actor instance tests.

pub(super) use std::sync::atomic::{AtomicBool, Ordering};
pub(super) use std::sync::Arc;
pub(super) use std::time::Duration;

pub(super) use async_trait::async_trait;
pub(super) use plexspaces_channel::mailbox::{Mailbox, MailboxConfig, MailboxReceiver};
pub(super) use plexspaces_proto::common::v1::Message;
pub(super) use ulid::Ulid;

pub(super) use crate::actor_instance::{ActorInstance, ActorState};
pub(super) use crate::behavior::MockBehavior;
pub(super) use crate::resource::ActorHealthExt;
pub(super) use crate::{
    ActorContext, ActorError, ActorId, ActorStateHandle as CoreActorStateHandle, BehaviorError,
};

pub(super) async fn actor_with_default_service_locator(
    id: ActorId,
    behavior: Box<dyn crate::Actor>,
    mailbox_pair: (Mailbox, MailboxReceiver),
    tenant_id: String,
    namespace: String,
) -> ActorInstance {
    let service_locator: Arc<dyn crate::ServiceLocator> =
        Arc::new(crate::TestServiceLocatorStub::new());
    // `ActorInstance::new` points the context's self_ref at the actor, so ctx.actor_id() never
    // panics inside the message loop.
    let context = ActorContext::new(
        "test-node".to_string(),
        tenant_id,
        namespace,
        service_locator,
        None,
    );
    ActorInstance::new(id, behavior, mailbox_pair, context)
}

/// Helper to create a test message
pub(super) fn create_test_message(payload: Vec<u8>) -> Message {
    Message {
        id: Ulid::new().to_string(),
        payload,
        ..Default::default()
    }
}

pub(super) fn runtime_actor_id(name: &str) -> ActorId {
    ActorId::new(name, "gen_server", "test-namespace", "test-node")
        .expect("test actor id should be valid")
}

pub(super) struct TerminateTrackingBehavior {
    pub(super) terminated: Arc<AtomicBool>,
}

pub(super) struct CheckpointTrackingBehavior {
    pub(super) count: i32,
    pub(super) observed_count: Arc<tokio::sync::RwLock<i32>>,
    pub(super) behavior_type: crate::BehaviorType,
}

impl CheckpointTrackingBehavior {
    async fn set_observed_count(&self) {
        *self.observed_count.write().await = self.count;
    }
}

#[async_trait]
impl crate::Actor for TerminateTrackingBehavior {
    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        _message: Message,
    ) -> Result<(), BehaviorError> {
        Ok(())
    }

    fn behavior_type(&self) -> crate::BehaviorType {
        crate::BehaviorType::GenServer
    }

    async fn terminate(
        &mut self,
        _ctx: &ActorContext,
        _reason: &crate::ExitReason,
    ) -> Result<(), crate::ActorError> {
        self.terminated.store(true, Ordering::SeqCst);
        Ok(())
    }
}

#[async_trait]
impl crate::Actor for CheckpointTrackingBehavior {
    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        message: Message,
    ) -> Result<(), BehaviorError> {
        if message.payload == b"inc".to_vec() {
            self.count += 1;
            self.set_observed_count().await;
        }
        Ok(())
    }

    fn behavior_type(&self) -> crate::BehaviorType {
        self.behavior_type.clone()
    }

    async fn capture_checkpoint_state(
        &mut self,
        _ctx: &ActorContext,
    ) -> Result<Option<Vec<u8>>, crate::ActorError> {
        serde_json::to_vec(&serde_json::json!({ "count": self.count }))
            .map(Some)
            .map_err(|e| crate::ActorError::BehaviorError(e.to_string()))
    }

    async fn restore_checkpoint_state(
        &mut self,
        _ctx: &ActorContext,
        state_data: &[u8],
    ) -> Result<bool, crate::ActorError> {
        let value: serde_json::Value = serde_json::from_slice(state_data)
            .map_err(|e| crate::ActorError::BehaviorError(e.to_string()))?;
        self.count = value
            .get("count")
            .and_then(|count| count.as_i64())
            .unwrap_or_default() as i32;
        self.set_observed_count().await;
        Ok(true)
    }
}

pub(super) async fn wait_for_count(observed_count: &Arc<tokio::sync::RwLock<i32>>, expected: i32) {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if *observed_count.read().await == expected {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("timed out waiting for actor state");
}

/// How long a test waits for an expected event before failing; generous so load never matters.
pub(super) const EVENT_TIMEOUT: Duration = Duration::from_secs(5);

/// Next value of `rx`, failing the test if none arrives.
pub(super) async fn next_event<T>(rx: &mut tokio::sync::mpsc::UnboundedReceiver<T>) -> T {
    tokio::time::timeout(EVENT_TIMEOUT, rx.recv())
        .await
        .expect("timed out waiting for an event")
        .expect("event channel closed")
}

/// Payload that makes [`RecordingBehavior`] fail the message.
pub(super) const FAIL_PAYLOAD: &[u8] = b"fail";

/// Behavior that reports every message it handles and fails messages with [`FAIL_PAYLOAD`].
pub(super) struct RecordingBehavior {
    pub(super) handled: tokio::sync::mpsc::UnboundedSender<Message>,
}

#[async_trait]
impl crate::Actor for RecordingBehavior {
    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        message: Message,
    ) -> Result<(), BehaviorError> {
        let fail = message.payload == FAIL_PAYLOAD;
        let _ = self.handled.send(message);
        if fail {
            return Err(BehaviorError::ProcessingError(
                "Intentional failure".to_string(),
            ));
        }
        Ok(())
    }

    fn behavior_type(&self) -> crate::BehaviorType {
        crate::BehaviorType::GenServer
    }
}

/// Mailbox pair with default configuration for the actor `id`.
pub(super) async fn default_mailbox(id: &ActorId) -> (Mailbox, MailboxReceiver) {
    Mailbox::new(
        MailboxConfig::default(),
        id.to_string(),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .expect("mailbox")
}

/// Unstarted actor with a fully wired context.
pub(super) async fn new_actor(name: &str, behavior: Box<dyn crate::Actor>) -> ActorInstance {
    let id = runtime_actor_id(name);
    let mailbox = default_mailbox(&id).await;
    actor_with_default_service_locator(
        id,
        behavior,
        mailbox,
        "test-tenant".to_string(),
        "test-namespace".to_string(),
    )
    .await
}

/// Message that names its type, as a handler or facet routes on it.
pub(super) fn typed_message(message_type: &str, payload: &[u8]) -> Message {
    Message {
        message_type: message_type.to_string(),
        ..create_test_message(payload.to_vec())
    }
}

/// Locator that serves a real [`ActorRegistry`], so replies sent through `ctx.send_reply` reach
/// the asker of `ActorRegistry::ask`.
pub(super) struct RegistryServiceLocator {
    registry: Arc<crate::ActorRegistry>,
    /// Serves virtual actors when set; `None` means the node has none.
    manager: Option<Arc<crate::VirtualActorManager>>,
    bus: Arc<plexspaces_common::event_bus::EventBus>,
}

#[async_trait]
impl crate::ServiceLocator for RegistryServiceLocator {
    fn is_shutdown_requested(&self) -> bool {
        false
    }

    fn event_bus(&self) -> Arc<plexspaces_common::event_bus::EventBus> {
        self.bus.clone()
    }

    async fn request_context_for_system_operations(&self) -> plexspaces_common::RequestContext {
        <plexspaces_common::RequestContext as plexspaces_common::RequestContextExt>::new_without_auth(
            "default".to_string(),
            "default".to_string(),
        )
    }

    async fn request_context_for_system_operations_with_namespace(
        &self,
        namespace: String,
    ) -> plexspaces_common::RequestContext {
        <plexspaces_common::RequestContext as plexspaces_common::RequestContextExt>::new_without_auth(
            "default".to_string(),
            namespace,
        )
    }

    async fn initialize_services(
        &self,
        _release_config: Option<plexspaces_proto::node::v1::ReleaseSpec>,
    ) -> Result<(), crate::ServiceInitError> {
        Ok(())
    }

    async fn is_auth_disabled(&self) -> bool {
        false
    }

    fn request_shutdown(&self) {}

    async fn actor_registry(&self) -> Option<Arc<crate::ActorRegistry>> {
        Some(Arc::clone(&self.registry))
    }

    async fn virtual_actor_manager(&self) -> Option<Arc<crate::VirtualActorManager>> {
        self.manager.clone()
    }
}

/// Lifecycle facet of a virtual actor that never activates by itself.
#[derive(Debug)]
pub(super) struct IdleVirtualFacet;

#[async_trait]
impl crate::VirtualActorLifecycleFacet for IdleVirtualFacet {
    async fn get_activation_strategy(&self) -> plexspaces_common::ActivationStrategy {
        plexspaces_common::ActivationStrategy::ActivationStrategyLazy
    }
    async fn get_lifecycle_state(&self) -> crate::VirtualActorLifecycleState {
        crate::VirtualActorLifecycleState {
            last_activated: None,
            activation_count: 0,
            idle_timeout: Duration::from_secs(300),
        }
    }
    async fn should_activate(&self) -> bool {
        false
    }
    async fn mark_activated(&self) {}
    async fn mark_deactivated(&self) {}
}

/// Registers `id` as a virtual actor of the test tenant in `manager`.
pub(super) async fn register_virtual(manager: &crate::VirtualActorManager, id: &ActorId) {
    let ctx = <plexspaces_common::RequestContext as plexspaces_common::RequestContextExt>::new_without_auth(
        TEST_TENANT.to_string(),
        TEST_NAMESPACE.to_string(),
    );
    let facet: Arc<tokio::sync::RwLock<Box<dyn crate::VirtualActorLifecycleFacet>>> =
        Arc::new(tokio::sync::RwLock::new(Box::new(IdleVirtualFacet)));
    let spec = plexspaces_proto::actor::v1::ActorSpawnSpec {
        identity: Some(plexspaces_proto::common::v1::ActorIdentity {
            name: id.name().to_string(),
            actor_type: id.actor_type().to_string(),
        }),
        namespace: TEST_NAMESPACE.to_string(),
        tenant_id: TEST_TENANT.to_string(),
        ..Default::default()
    };
    manager
        .register(&ctx, id.clone(), facet, spec)
        .await
        .expect("register virtual actor");
}

/// Tenant every actor of these tests runs in.
pub(super) const TEST_TENANT: &str = "test-tenant";
/// Namespace every actor of these tests runs in.
pub(super) const TEST_NAMESPACE: &str = "test-namespace";

/// A started actor registered in a real registry, so tests can ask it and read the reply.
pub(super) struct Registered {
    pub(super) actor: ActorInstance,
    pub(super) registry: Arc<crate::ActorRegistry>,
    pub(super) handle: tokio::task::JoinHandle<()>,
}

impl Registered {
    /// Asks the actor a control `message` (a `__PING__`) the way the framework does.
    pub(super) async fn ask_framework(&self, message: Message) -> Message {
        let ctx = <plexspaces_common::RequestContext as plexspaces_common::RequestContextExt>::new_without_auth(
            TEST_TENANT.to_string(),
            TEST_NAMESPACE.to_string(),
        );
        self.registry
            .ask_framework(
                &ctx,
                self.actor.id(),
                message,
                EVENT_TIMEOUT,
                ulid::Ulid::new().to_string(),
            )
            .await
            .expect("the actor replies")
    }

    /// Asks the actor `message` and returns the reply.
    pub(super) async fn ask(&self, message: Message) -> Message {
        let ctx = <plexspaces_common::RequestContext as plexspaces_common::RequestContextExt>::new_without_auth(
            TEST_TENANT.to_string(),
            TEST_NAMESPACE.to_string(),
        );
        self.registry
            .ask(&ctx, self.actor.id(), message, EVENT_TIMEOUT)
            .await
            .expect("the actor replies")
    }
}

/// Starts `actor` (built with [`registered_actor`]) and registers it.
pub(super) async fn start_registered(
    mut actor: ActorInstance,
    registry: Arc<crate::ActorRegistry>,
) -> Registered {
    let handle = actor.start().await.expect("start");
    actor
        .register_started(
            &registry,
            plexspaces_proto::actor::v1::ActorVisibility::ActorVisibilityPublic,
        )
        .await
        .unwrap();
    Registered {
        actor,
        registry,
        handle,
    }
}

/// Unstarted actor whose context serves `registry` through its locator.
pub(super) async fn registered_actor(
    name: &str,
    behavior: Box<dyn crate::Actor>,
    registry: &Arc<crate::ActorRegistry>,
) -> ActorInstance {
    registered_actor_with_manager(name, behavior, registry, None).await
}

/// Like [`registered_actor`], on a node that serves virtual actors through `manager`.
pub(super) async fn registered_actor_with_manager(
    name: &str,
    behavior: Box<dyn crate::Actor>,
    registry: &Arc<crate::ActorRegistry>,
    manager: Option<Arc<crate::VirtualActorManager>>,
) -> ActorInstance {
    let id = runtime_actor_id(name);
    let mailbox = default_mailbox(&id).await;
    let locator: Arc<dyn crate::ServiceLocator> = Arc::new(RegistryServiceLocator {
        registry: Arc::clone(registry),
        manager,
        bus: Arc::new(plexspaces_common::event_bus::EventBus::new(Arc::new(
            plexspaces_channel::ChannelServiceImpl::new(),
        ))),
    });
    let context = ActorContext::new(
        "test-node".to_string(),
        TEST_TENANT.to_string(),
        TEST_NAMESPACE.to_string(),
        locator,
        None,
    );
    ActorInstance::new(id, behavior, mailbox, context)
}

/// Registry of the node `test-node`, the node of every test actor.
pub(super) async fn test_registry() -> Arc<crate::ActorRegistry> {
    Arc::new(crate::ActorRegistry::new(
        "test-node".to_string(),
        crate::in_memory_object_registry().await,
        Arc::new(crate::NoMetricScopes),
    ))
}

/// Durability facet over an in-memory SQLite journal, for tests that need a facet with a
/// side-effect recorder.
pub(super) async fn durability_facet() -> Box<plexspaces_journaling::DurabilityFacet> {
    let storage: Arc<dyn plexspaces_journaling::JournalStorage> = Arc::new(
        plexspaces_journaling::SqliteJournalStorage::new(":memory:")
            .await
            .expect("sqlite journal"),
    );
    Box::new(plexspaces_journaling::DurabilityFacet::new(
        storage,
        serde_json::json!({ "checkpoint_interval": 1, "replay_on_activation": true, "state_schema_version": 1 }),
        50,
    ))
}

/// Checks a running actor that carries a durability facet: facet attached and recorder installed.
pub(super) async fn assert_running_with_durability(actor: &ActorInstance) {
    assert_eq!(actor.state().await, ActorState::ActorStateActive);
    assert_eq!(actor.list_facets().await, vec!["durability".to_string()]);
    assert!(
        actor.context().side_effect_recorder().is_some(),
        "recorder installed with the facet"
    );
}

/// Checks everything the shared teardown guarantees after the actor ended for `reason` (the
/// `reason` label of `plexspaces_actor_terminate_total`): terminal state, facets detached,
/// recorder cleared, one terminate count, and a later stop that does nothing.
pub(super) async fn assert_torn_down(
    actor: &ActorInstance,
    recorder: &super::recorder::RegistrationRecorder,
    reason: &str,
) {
    use crate::actor_instance::shutdown::ShutdownOutcome;

    assert_eq!(actor.state().await, ActorState::ActorStateTerminated);
    assert!(actor.list_facets().await.is_empty(), "facets detached");
    assert!(
        actor.context().side_effect_recorder().is_none(),
        "recorder cleared"
    );
    assert_eq!(
        recorder.counter_sum("plexspaces_actor_terminate_total", &[("reason", reason)]),
        1
    );
    assert_eq!(
        recorder.counter_sum("plexspaces_actor_terminate_total", &[]),
        1,
        "terminate ran once"
    );
    assert_eq!(
        actor.runtime_handle().shutdown().await,
        ShutdownOutcome::Skipped
    );
}

/// Facet that reports every lifecycle hook it receives as `"<type>:<hook>"`.
pub(super) struct ProbeFacet {
    facet_type: &'static str,
    priority: i32,
    events: tokio::sync::mpsc::UnboundedSender<String>,
    fail_on_exit: bool,
}

impl ProbeFacet {
    /// Facet of type `facet_type` with `priority` that reports into `events`.
    pub(super) fn new(
        facet_type: &'static str,
        priority: i32,
        events: tokio::sync::mpsc::UnboundedSender<String>,
    ) -> Self {
        Self {
            facet_type,
            priority,
            events,
            fail_on_exit: false,
        }
    }

    /// Makes the facet's `on_exit` hook fail after reporting.
    pub(super) fn failing_on_exit(mut self) -> Self {
        self.fail_on_exit = true;
        self
    }

    fn report(&self, hook: &str) {
        let _ = self.events.send(format!("{}:{hook}", self.facet_type));
    }
}

#[async_trait]
impl plexspaces_facet::Facet for ProbeFacet {
    fn facet_type(&self) -> &str {
        self.facet_type
    }

    fn get_config(&self) -> serde_json::Value {
        serde_json::json!({})
    }

    fn get_priority(&self) -> i32 {
        self.priority
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    async fn on_attach(
        &mut self,
        _actor_id: &str,
        _config: serde_json::Value,
    ) -> Result<(), plexspaces_facet::FacetError> {
        self.report("on_attach");
        Ok(())
    }

    async fn on_detach(&mut self, _actor_id: &str) -> Result<(), plexspaces_facet::FacetError> {
        self.report("on_detach");
        Ok(())
    }

    async fn on_init_complete(
        &mut self,
        _actor_id: &str,
    ) -> Result<(), plexspaces_facet::FacetError> {
        self.report("on_init_complete");
        Ok(())
    }

    async fn on_terminate_start(
        &mut self,
        _actor_id: &str,
        _reason: &crate::ExitReason,
    ) -> Result<(), plexspaces_facet::FacetError> {
        self.report("on_terminate_start");
        Ok(())
    }

    async fn on_exit(
        &mut self,
        _actor_id: &str,
        _from: &str,
        _reason: &crate::ExitReason,
    ) -> Result<(), plexspaces_facet::FacetError> {
        self.report("on_exit");
        if self.fail_on_exit {
            return Err(plexspaces_facet::FacetError::InterceptionFailed(
                "exit hook failed".to_string(),
            ));
        }
        Ok(())
    }
}

/// SQLite-backed (durable) mailbox pair for the actor `id`.
pub(super) async fn durable_mailbox(id: &ActorId) -> (Mailbox, MailboxReceiver) {
    plexspaces_channel::mailbox::MailboxBuilder::new()
        .with_scope(TEST_TENANT, TEST_NAMESPACE)
        .with_sqlite(":memory:".into())
        .build(id.to_string())
        .await
        .expect("durable mailbox")
}

/// Unstarted actor over the given mailbox.
pub(super) async fn actor_with_mailbox(
    name: &str,
    behavior: Box<dyn crate::Actor>,
    mailbox: (Mailbox, MailboxReceiver),
) -> ActorInstance {
    actor_with_default_service_locator(
        runtime_actor_id(name),
        behavior,
        mailbox,
        TEST_TENANT.to_string(),
        TEST_NAMESPACE.to_string(),
    )
    .await
}
