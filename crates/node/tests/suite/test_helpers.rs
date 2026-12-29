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

//! Test helper functions to replace deprecated Node methods

use plexspaces_actor::ActorRef;
use plexspaces_actor::{
    ActorId, ActorRegistry, RequestContext, RequestContextExt, VirtualActorMetadata,
};
use plexspaces_node::Node;
use std::sync::Arc;
use tonic::metadata::MetadataValue;
use tonic::Request;

/// Stamps `req` as the gRPC auth layer would for a caller whose token reaches every namespace of
/// its tenant (`x-allowed-namespaces: *`) and marks it as processed by a layer that
/// authenticates. Tests that call a service in process with auth on bypass the layer, so without
/// this the service sees no grant and refuses every namespace, and a request without the marker
/// is not authenticated.
/// Sets `node`'s security config the way a release does: in its spec's runtime config, which
/// `Node::start` registers again, and on the locator now. Registering it on the locator alone
/// would be replaced by the spec's runtime config at start.
pub async fn set_node_security(node: &Node, security: plexspaces_proto::node::v1::SecurityConfig) {
    let mut spec = node.get_release_spec().await.unwrap_or_default();
    spec.runtime.get_or_insert_with(Default::default).security = Some(security.clone());
    node.set_release_spec(spec).await;
    node.service_locator()
        .register_security_config(security)
        .await.expect("valid security config");
}

pub fn grant_all_namespaces<T>(req: &mut Request<T>) {
    req.metadata_mut()
        .insert("x-allowed-namespaces", MetadataValue::from_static("*"));
    req.extensions_mut()
        .insert(plexspaces_actor::AuthLayerApplied::new(true));
}

/// The deploy service on top of `service`, the way the node mounts it.
pub fn deployer(
    service: &plexspaces_services::application_service::ApplicationServiceImpl,
) -> plexspaces_services::application_service::ApplicationDeployServiceImpl {
    plexspaces_services::application_service::ApplicationDeployServiceImpl::new(service.clone())
}

/// Builds a gRPC Request with x-tenant-id and x-namespace metadata so ApplicationService
/// (request_context_from_grpc_request) accepts the request when auth is enabled.
pub fn app_request_with_tenant<T: Send>(body: T) -> Request<T> {
    let mut req = Request::new(body);
    req.metadata_mut().insert(
        "x-tenant-id",
        MetadataValue::try_from("test-tenant").unwrap(),
    );
    req.metadata_mut()
        .insert("x-namespace", MetadataValue::try_from("default").unwrap());
    grant_all_namespaces(&mut req);
    req
}

/// Scope of the tenant [`app_request_with_tenant`] deploys under, for asking the application
/// manager about an application of that tenant.
pub fn app_tenant_ctx() -> RequestContext {
    RequestContext::new_without_auth("test-tenant".to_string(), "default".to_string())
}

/// Request scope of the actors node integration tests spawn: the `default` tenant and the
/// namespace of the actor id.
pub fn helper_ctx(actor_id: &ActorId) -> RequestContext {
    RequestContext::new_without_auth("default".to_string(), actor_id.namespace().to_string())
}

/// The tenant and namespace of [`test_runtime_actor_id`] / [`test_actor_id`] actors: the scope
/// their behavior classes are registered in (the behavior registry is keyed by scope).
pub fn default_behavior_scope() -> RequestContext {
    RequestContext::new_without_auth("default".to_string(), "default".to_string())
}

/// Registers `class` as a no-op actor in the scope an application named `application` of the
/// `test-tenant` spawns its spec children in (its tenant and its name).
pub async fn register_noop_class(node: &Node, application: &str, class: &str) {
    use plexspaces_actor::ServiceLocator;
    let scope =
        RequestContext::new_without_auth("test-tenant".to_string(), application.to_string());
    node.service_locator()
        .get_behavior_registry()
        .await
        .expect("the service locator owns the behavior registry")
        .register_simple(&scope, application, class.to_string(), || async {
            Ok(Box::new(plexspaces_actor::behavior::MockBehavior::new())
                as Box<dyn plexspaces_actor::Actor>)
        })
        .await
        .expect("each test registers its class once per application");
}

/// Build a canonical actor ID for tests that register concrete runtime actors.
pub fn test_runtime_actor_id(name: &str, node_id: &str) -> ActorId {
    ActorId::new(name, "gen_server", "default", node_id)
        .expect("test runtime actor IDs must be valid")
}

/// Build a canonical actor ID for generic node integration tests.
pub fn test_actor_id(name: &str, node_id: &str) -> ActorId {
    ActorId::new(name, "test_actor", "default", node_id).expect("test actor IDs must be valid")
}

/// Same semantics as the former `Node::check_virtual_actor_exists` (virtual manager as source of truth).
///
/// Returns `(exists, is_active, is_virtual)` where `exists` means instance metadata is registered
/// (`get_metadata` is `Some`), matching passivated actors that remain in the virtual registry.
pub async fn check_virtual_actor_exists_triplet(
    node: &Node,
    actor_id: &ActorId,
) -> (bool, bool, bool) {
    let Some(manager) = node.service_locator().virtual_actor_manager().await else {
        return (false, false, false);
    };
    let exists = manager
        .get_metadata(&helper_ctx(actor_id), actor_id)
        .await
        .is_some();
    let is_virtual = manager.is_virtual(&helper_ctx(actor_id), actor_id).await;
    let is_active = if is_virtual {
        manager.is_active(&helper_ctx(actor_id), actor_id).await
    } else {
        false
    };
    (exists, is_active, is_virtual)
}

/// Read virtual actor metadata via [`ServiceLocator::virtual_actor_manager`].
pub async fn virtual_actor_metadata_optional(
    node: &Node,
    actor_id: &ActorId,
) -> Option<VirtualActorMetadata> {
    let manager = node.service_locator().virtual_actor_manager().await?;
    manager.get_metadata(&helper_ctx(actor_id), actor_id).await
}

async fn actor_exists_locally(actor_registry: &ActorRegistry, actor_id: &ActorId) -> bool {
    if actor_registry
        .lookup_actor(&helper_ctx(actor_id), actor_id)
        .await
        .is_some()
    {
        return true;
    }
    if actor_registry
        .registered_actor_ids()
        .await
        .contains(actor_id)
    {
        return true;
    }
    false
}

/// Lookup ActorRef for a **live** actor in the registry.
///
/// Returns the registered `ActorRef` by downcasting the `MessageSender` stored in the live
/// registry. Returns `None` if the actor is not currently active (e.g., lazy virtual actors
/// that have not yet been activated, or actors on remote nodes).
///
/// For lazy virtual actors use `registry_tell` / `registry_ask` which route through
/// `ActorRegistry` and trigger activation automatically on the first message.
pub async fn lookup_actor_ref(
    node: &Node,
    actor_id: &ActorId,
) -> Result<Option<ActorRef>, plexspaces_node::NodeError> {
    lookup_actor_ref_in(node, &helper_ctx(actor_id), actor_id).await
}

/// [`lookup_actor_ref`] in an explicit tenant scope.
pub async fn lookup_actor_ref_in(
    node: &Node,
    ctx: &RequestContext,
    actor_id: &ActorId,
) -> Result<Option<ActorRef>, plexspaces_node::NodeError> {
    let actor_registry: Arc<ActorRegistry> = node
        .service_locator()
        .actor_registry()
        .await
        .ok_or_else(|| {
            plexspaces_node::NodeError::ConfigError("ActorRegistry not found".to_string())
        })?;

    // Return the live ActorRef by downcasting the registered MessageSender directly.
    if let Some(sender) = actor_registry.lookup_actor(ctx, actor_id).await {
        if let Some(actor_ref) = sender.as_any().downcast_ref::<ActorRef>() {
            return Ok(Some(actor_ref.clone()));
        }
    }

    Ok(None)
}

/// Send a message to an actor via the registry (fire-and-forget).
///
/// Routes through `ActorRegistry.tell()` which automatically activates lazy virtual actors
/// on the first message. Use this instead of `ActorRef.tell()` for virtual actors.
pub async fn registry_tell(
    node: &Node,
    actor_id: &ActorId,
    message: plexspaces_actor::Message,
) -> Result<(), plexspaces_node::NodeError> {
    let actor_registry: Arc<ActorRegistry> = node
        .service_locator()
        .actor_registry()
        .await
        .ok_or_else(|| {
            plexspaces_node::NodeError::ConfigError("ActorRegistry not found".to_string())
        })?;
    let ctx = helper_ctx(actor_id);
    actor_registry
        .tell(&ctx, actor_id, message)
        .await
        .map_err(|e| plexspaces_node::NodeError::ConfigError(e.to_string()))
}

/// Send a request-reply message to an actor via the registry.
///
/// Routes through `ActorRegistry.ask()` which automatically activates lazy virtual actors.
pub async fn registry_ask(
    node: &Node,
    actor_id: &ActorId,
    message: plexspaces_actor::Message,
    timeout: std::time::Duration,
) -> Result<plexspaces_actor::Message, plexspaces_node::NodeError> {
    let actor_registry: Arc<ActorRegistry> = node
        .service_locator()
        .actor_registry()
        .await
        .ok_or_else(|| {
            plexspaces_node::NodeError::ConfigError("ActorRegistry not found".to_string())
        })?;
    let ctx = plexspaces_actor::RequestContext::new_without_auth(
        "default".to_string(),
        "default".to_string(),
    );
    actor_registry
        .ask(&ctx, actor_id, message, timeout)
        .await
        .map_err(|e| plexspaces_node::NodeError::ConfigError(e.to_string()))
}

/// Asserts that a virtual actor is active.
///
/// `ActorRegistry::tell`/`ask` await activation before returning, so the actor is already
/// active once the triggering call has completed; no waiting or polling is needed.
pub async fn assert_virtual_actor_active(node: &Node, actor_id: &ActorId) {
    let (_, is_active, _) = check_virtual_actor_exists_triplet(node, actor_id).await;
    assert!(
        is_active,
        "virtual actor {actor_id} should be active after the triggering message completed"
    );
}

/// Activate a virtual actor (replaces Node::activate_virtual_actor)
pub async fn activate_virtual_actor(
    node: &Node,
    actor_id: &ActorId,
) -> Result<ActorRef, plexspaces_node::NodeError> {
    // Get ActorFactory from ServiceLocator
    let actor_factory: Arc<dyn plexspaces_actor::ActorFactory> = node
        .service_locator()
        .get_actor_factory()
        .await
        .ok_or_else(|| {
            plexspaces_node::NodeError::ConfigError("ActorFactory not found".to_string())
        })?;

    // Use ActorFactory to activate
    actor_factory
        .activate_virtual_actor(&helper_ctx(actor_id), actor_id)
        .await
        .map_err(|e| {
            plexspaces_node::NodeError::ActorRegistrationFailed(
                actor_id.clone().into(),
                e.to_string(),
            )
        })?;

    // Get ActorRef from ActorRegistry
    lookup_actor_ref(node, actor_id)
        .await?
        .ok_or_else(|| plexspaces_node::NodeError::ActorNotFound(actor_id.to_string()))
}

/// Helper to register an actor with MessageSender (replaces register_local) without a tenant,
/// the scope of the system-operations context.
pub async fn register_actor_with_message_sender(
    node: &Node,
    actor_id: &ActorId,
    mailbox: Arc<plexspaces_channel::mailbox::Mailbox>,
) {
    register_actor_for_tenant(node, "", actor_id, mailbox).await;
}

/// Registers an actor with MessageSender in the given tenant.
pub async fn register_actor_for_tenant(
    node: &Node,
    tenant_id: &str,
    actor_id: &ActorId,
    mailbox: Arc<plexspaces_channel::mailbox::Mailbox>,
) {
    let ctx = plexspaces_actor::RequestContext::new_without_auth(
        tenant_id.to_string(),
        actor_id.namespace().to_string(),
    );
    let wrapper = Arc::new(ActorRef::local(
        actor_id.clone(),
        tenant_id.to_string(),
        ctx.namespace().to_string(),
        mailbox,
        node.service_locator()
            .actor_registry()
            .await
            .expect("actor registry"),
        plexspaces_proto::actor::v1::ActorVisibility::ActorVisibilityPublic,
    ));
    let actor_registry: Arc<ActorRegistry> = node
        .service_locator()
        .actor_registry()
        .await
        .ok_or_else(|| {
            plexspaces_node::NodeError::ConfigError("ActorRegistry not found".to_string())
        })
        .unwrap();
    actor_registry
        .register_actor(
            &ctx,
            plexspaces_actor::ActorRegistrationParams {
                actor_id: actor_id.clone(),
                sender: wrapper,
                actor_type: actor_id.actor_type().to_string(),
                config: None,
                instance: None,
                behavior_kind: None,
            },
        )
        .await
        .unwrap();
}

/// Unregister an actor (replaces Node::unregister_actor)
pub async fn unregister_actor_helper(
    node: &Node,
    actor_id: &ActorId,
) -> Result<(), plexspaces_node::NodeError> {
    // Delegate to ActorRegistry (handles all cleanup)
    let actor_registry: Arc<ActorRegistry> = node
        .service_locator()
        .actor_registry()
        .await
        .ok_or_else(|| {
            plexspaces_node::NodeError::ConfigError("ActorRegistry not found".to_string())
        })?;
    actor_registry
        .unregister_with_cleanup(&helper_ctx(actor_id), actor_id)
        .await
        .map_err(|e| {
            plexspaces_node::NodeError::ActorRegistrationFailed(actor_id.clone(), e.to_string())
        })
}

/// Find actor location (replaces Node::find_actor)
pub async fn find_actor_helper(
    node: &Node,
    actor_id: &ActorId,
) -> Result<plexspaces_node::ActorLocation, plexspaces_node::NodeError> {
    // Get ActorRegistry from ServiceLocator
    let actor_registry: Arc<ActorRegistry> = node
        .service_locator()
        .actor_registry()
        .await
        .ok_or_else(|| {
            plexspaces_node::NodeError::ConfigError("ActorRegistry not found".to_string())
        })?;

    if actor_exists_locally(&actor_registry, actor_id).await {
        Ok(plexspaces_node::ActorLocation::Local(actor_id.clone()))
    } else {
        let node_id = actor_id.node_id().to_string();
        if node_id != node.id().as_str() {
            Ok(plexspaces_node::ActorLocation::Remote(
                plexspaces_node::NodeId::from(node_id),
            ))
        } else {
            Err(plexspaces_node::NodeError::ActorNotFound(
                actor_id.to_string(),
            ))
        }
    }
}

/// Spawn actor using ActorFactory (replaces Node::spawn_actor)
///
/// Uses `spawn_built_actor_impl` to register the pre-built actor directly, bypassing
/// BehaviorRegistry. This allows test nodes to spawn actors without registering a
/// BehaviorRegistry (which is only needed for type-driven spawning via actor_type string).
pub async fn spawn_actor_helper(
    node: &Node,
    actor: plexspaces_actor::ActorInstance,
) -> Result<ActorRef, plexspaces_node::NodeError> {
    use plexspaces_actor::ActorFactoryImpl;

    // spawn_built_actor_impl (registers a pre-built actor without the BehaviorRegistry) is
    // only on the concrete ActorFactoryImpl, registered by name in the ServiceLocator.
    let factory_impl: Arc<ActorFactoryImpl> = node
        .service_locator()
        .actor_factory_impl()
        .await
        .ok_or_else(|| {
            plexspaces_node::NodeError::ConfigError(
                "ActorFactoryImpl not found in ServiceLocator. Ensure Node::start() has been called."
                    .to_string(),
            )
        })?;

    // Extract actor_type before spawning
    let behavior_type = actor.behavior().read().await.behavior_type();
    let actor_type_str = match behavior_type {
        plexspaces_actor::BehaviorType::GenServer => "GenServer".to_string(),
        plexspaces_actor::BehaviorType::GenEvent => "GenEvent".to_string(),
        plexspaces_actor::BehaviorType::GenStateMachine => "GenStateMachine".to_string(),
        plexspaces_actor::BehaviorType::Workflow => "Workflow".to_string(),
        plexspaces_actor::BehaviorType::Custom(ref s) => s.clone(),
    };

    let ctx = plexspaces_actor::RequestContext::new_without_auth(
        "default".to_string(),
        "default".to_string(),
    );

    factory_impl
        .spawn_built_actor_impl(
            &ctx,
            Arc::new(actor),
            actor_type_str,
            std::collections::HashMap::new(),
            plexspaces_proto::actor::v1::ActorVisibility::ActorVisibilityPublic,
            vec![],
        )
        .await
        .map_err(|e| {
            plexspaces_node::NodeError::ConfigError(format!(
                "Failed to spawn actor via ActorFactory: {}",
                e
            ))
        })
}

/// Builds a JSON-payload mailbox message with the given `message_type`.
pub fn json_message(
    value: &serde_json::Value,
    message_type: &str,
) -> plexspaces_channel::mailbox::Message {
    let mut message = plexspaces_channel::mailbox::new_message(
        serde_json::to_vec(value).expect("Failed to serialize JSON message"),
    );
    message.message_type = message_type.to_string();
    message
}

/// No-op GenServer behavior: facets intercept the messages under test and reply themselves.
pub struct FacetEchoBehavior;

#[async_trait::async_trait]
impl plexspaces_actor::Actor for FacetEchoBehavior {
    async fn handle_message(
        &mut self,
        _ctx: &plexspaces_actor::ActorContext,
        _message: plexspaces_proto::common::v1::Message,
    ) -> Result<(), plexspaces_actor::BehaviorError> {
        Ok(())
    }

    fn behavior_type(&self) -> plexspaces_actor::BehaviorType {
        plexspaces_actor::BehaviorType::GenServer
    }
}

/// Builds an in-memory node whose `gen_server` behavior is [`FacetEchoBehavior`].
pub async fn build_facet_test_node(node_id: &str) -> Arc<Node> {
    Arc::new(
        plexspaces_node::NodeBuilder::new(node_id)
            .with_in_memory_backends()
            .build()
            .await,
    )
}

/// Registers the `gen_server` class of [`FacetEchoBehavior`] in the scope of `ctx`; repeated
/// calls of the same scope replace the entry with an identical one.
async fn register_facet_echo(node: &Node, ctx: &RequestContext) {
    use plexspaces_actor::ServiceLocator;
    node.service_locator()
        .get_behavior_registry()
        .await
        .expect("the service locator owns the behavior registry")
        .register_simple(ctx, "facet-test", "gen_server", || {
            Box::pin(
                async move { Ok(Box::new(FacetEchoBehavior) as Box<dyn plexspaces_actor::Actor>) },
            )
        })
        .await
        .expect("the facet test registers the class once per scope");
}

/// Spawns a `gen_server` actor carrying `facets` and returns its live `ActorRef`.
///
/// `Node::spawn` returns only after the actor is registered, so no waiting is needed.
pub async fn spawn_facet_actor(
    node: &Node,
    ctx: &RequestContext,
    actor_name: &str,
    facets: Vec<Box<dyn plexspaces_facet::Facet>>,
) -> (ActorRef, ActorId) {
    let actor_id = ActorId::new(
        actor_name,
        "gen_server",
        ctx.namespace(),
        node.id().as_str(),
    )
    .expect("test actor id should be valid");
    register_facet_echo(node, ctx).await;
    node.spawn(
        ctx,
        &actor_id,
        "gen_server",
        vec![],
        None,
        std::collections::HashMap::new(),
        facets,
    )
    .await
    .expect("Failed to spawn actor");
    let actor_ref = lookup_actor_ref_in(node, ctx, &actor_id)
        .await
        .expect("lookup should succeed")
        .expect("spawned actor should be registered");
    (actor_ref, actor_id)
}

pub use plexspaces_test_utils::wait::HANG_GUARD;

/// A node serving on a task of its own. The task is aborted when this is dropped, so the server
/// does not outlive the test that started it.
#[derive(Debug)]
pub struct RunningNode {
    task: tokio::task::JoinHandle<Result<(), plexspaces_node::NodeError>>,
}

impl Drop for RunningNode {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Runs `node.start()` on a task and returns once [`Node::wait_ready`] says the node serves, or
/// with the error `start()` gave up with (a configuration the node refuses to run with).
///
/// # Panics
/// If `start()` returns without an error, or the node is not ready within [`HANG_GUARD`].
pub async fn start_node_until_listening(
    node: Arc<Node>,
) -> Result<RunningNode, plexspaces_node::NodeError> {
    let ready_node = node.clone();
    let task = tokio::spawn(async move { node.start().await });
    let ready = tokio::time::timeout(HANG_GUARD, ready_node.wait_ready())
        .await
        .expect("node was not ready in time");
    match ready {
        Ok(()) => Ok(RunningNode { task }),
        // `wait_ready` gives up only once `start` has ended, so the task's result is at hand.
        Err(not_ready) => match task.await.expect("node start task panicked") {
            Err(error) => Err(error),
            Ok(()) => panic!("node stopped while starting: {not_ready}"),
        },
    }
}

/// The next `__DOWN__` in `mailbox`, skipping other messages; each wait for a message lasts at
/// most `wait`.
async fn next_down(
    mailbox: &mut plexspaces_channel::mailbox::MailboxReceiver,
    wait: std::time::Duration,
) -> Option<plexspaces_proto::common::v1::Message> {
    while let Some(message) = mailbox.dequeue_with_timeout(Some(wait)).await {
        if message.message_type == "__DOWN__"
            || message
                .headers
                .get("type")
                .is_some_and(|kind| kind == "__DOWN__")
        {
            return Some(message);
        }
    }
    None
}

/// Waits for a `__DOWN__` to reach `mailbox`; `None` only when none arrives within
/// [`HANG_GUARD`].
pub async fn wait_for_down(
    mailbox: &mut plexspaces_channel::mailbox::MailboxReceiver,
) -> Option<plexspaces_proto::common::v1::Message> {
    next_down(mailbox, HANG_GUARD).await
}

/// A `__DOWN__` already in `mailbox`, without waiting. For asserting that none was delivered
/// after the call that would have delivered it has returned: DOWN is delivered inside that call,
/// so there is nothing left to wait for.
pub async fn down_already_delivered(
    mailbox: &mut plexspaces_channel::mailbox::MailboxReceiver,
) -> Option<plexspaces_proto::common::v1::Message> {
    next_down(mailbox, std::time::Duration::ZERO).await
}

/// Waits until the actors registered on `node` satisfy `ready`, re-checking on every lifecycle
/// event of the registry. Returns false if that does not happen within [`HANG_GUARD`].
///
/// The subscription is taken before the first check, so a registration that lands between the
/// check and the wait still wakes the next one.
pub async fn wait_until_registered(
    node: &Node,
    ready: impl Fn(&std::collections::HashSet<ActorId>) -> bool,
) -> bool {
    use plexspaces_actor::ServiceLocator;
    let registry = node
        .service_locator()
        .actor_registry()
        .await
        .expect("ActorRegistry not found");
    let system = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    let mut subscription = registry
        .subscribe_lifecycle_events(&system)
        .expect("lifecycle subscription");
    let satisfied = async {
        loop {
            if ready(&registry.registered_actor_ids().await) {
                return true;
            }
            if subscription.events.recv().await.is_none() {
                return false;
            }
        }
    };
    let outcome = tokio::time::timeout(HANG_GUARD, satisfied)
        .await
        .unwrap_or(false);
    registry.unsubscribe_lifecycle_events(subscription.id);
    outcome
}

/// Collects everything a `tracing` subscriber writes.
#[derive(Clone, Default)]
pub struct LogCapture(Arc<std::sync::Mutex<Vec<u8>>>);

impl LogCapture {
    /// Everything logged so far.
    pub fn output(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl std::io::Write for LogCapture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogCapture {
    type Writer = LogCapture;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Captures what the current thread logs until the returned guard is dropped. The test runtime
/// is single-threaded, so the thread-local default also covers the tasks a test spawns.
pub fn capture_logs() -> (LogCapture, tracing::subscriber::DefaultGuard) {
    let logs = LogCapture::default();
    let guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_ansi(false)
            .finish(),
    );
    (logs, guard)
}

/// Waits until a node whose `start()` runs on another task has registered itself in the node
/// registry, which `start()` does before it serves. The deadline only guards against a node
/// that never starts.
pub async fn wait_for_node_registered(node: &Arc<Node>) {
    use plexspaces_actor::ServiceLocator;
    let node_id = node.id().as_str().to_string();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while tokio::time::Instant::now() < deadline {
        tokio::task::yield_now().await;
        let Some(registry) = node.service_locator().get_node_registry().await else {
            continue;
        };
        let ctx = node
            .service_locator()
            .request_context_for_system_operations()
            .await;
        if let Ok((nodes, _)) = registry.list_nodes(&ctx, None, 100, "").await {
            if nodes.iter().any(|n| n.node_id == node_id) {
                return;
            }
        }
    }
    panic!("node {node_id} did not register within 30s");
}

/// Answers every ask with the bytes it received, so a test sees them unchanged.
pub struct EchoActor;

#[async_trait::async_trait]
impl plexspaces_actor::Actor for EchoActor {
    async fn handle_message(
        &mut self,
        ctx: &plexspaces_actor::ActorContext,
        msg: plexspaces_actor::Message,
    ) -> Result<(), plexspaces_actor::BehaviorError> {
        let correlation_id = msg.correlation_id.clone();
        let (receiver_id, sender_id) = (msg.receiver_id.clone(), msg.sender_id.clone());
        let reply = plexspaces_actor::Message {
            id: ulid::Ulid::new().to_string(),
            payload: msg.payload,
            correlation_id: correlation_id.clone(),
            ..Default::default()
        };
        let own_id = plexspaces_actor::ActorId::from_canonical(&receiver_id)
            .map_err(|e| plexspaces_actor::BehaviorError::ProcessingError(e.to_string()))?;
        ctx.send_reply(Some(correlation_id.as_str()), &sender_id, own_id, reply)
            .await
            .map_err(|e| plexspaces_actor::BehaviorError::ProcessingError(e.to_string()))?;
        Ok(())
    }

    fn behavior_type(&self) -> plexspaces_actor::BehaviorType {
        plexspaces_actor::BehaviorType::GenServer
    }
}
