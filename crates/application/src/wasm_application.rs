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

//! WASM Application Implementation
//!
//! Implements Application trait for WASM-based applications. WASM applications
//! contain supervisor trees and actors compiled to WebAssembly, enabling
//! polyglot actor deployment.
//!
//! - WASM module contains application code (supervisors + actors)
//! - Framework (Rust) provides services, runtime, infrastructure
//! - Actors (WASM) provide business logic
//!
//! ## Design Principles
//! - WASM = Actor implementation (like Lambda function code)
//! - Framework provides infrastructure, WASM provides business logic
//! - Application-level deployment (entire application, not individual actors)

use crate::tree_assembly::{TreeAssembly, WorkerSpecs};
use crate::{Application, ApplicationError, ApplicationNode, ApplicationState};
use async_trait::async_trait;
use plexspaces_actor::actor_types::Actor;
use plexspaces_actor::{
    wasm_root_supervisor_actor_type_from_application_name,
    wasm_worker_actor_type_from_application_name, ActorError, ActorId, BehaviorError, BehaviorType,
    RequestContextExt,
};
use plexspaces_common::AppGrant;
use plexspaces_proto::application::v1::ApplicationSpec;
use plexspaces_proto::common::v1::Message;
use plexspaces_proto::supervision::v1::SupervisorSpec;
use plexspaces_proto::v1::application::HealthStatus;
use plexspaces_wasm_runtime::{
    deployment_service::WasmDeploymentService, WasmInstance, WasmRuntime,
};
use prost::Message as ProstMessage;

use crate::child_spec_util::{
    child_build_spec, child_spawn_spec, collect_child_specs, register_virtual_definitions,
};
use plexspaces_actor::child_spec::ProtoRestartPolicy;
use plexspaces_actor::{ChildSpec as ActorChildSpec, StartedChild, Supervisor};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;

/// Tries to get application-level message type (handler name) from JSON payload.
///
/// **Canonical payload key**: `message_type`. Accepted aliases: `op` (SDK shorthand), `msg_type`.
/// Check order: `message_type` → `op` → `msg_type` so all SDKs and clients can use one
/// consistent name.
/// Used for GenServer handler names and Workflow routing (workflow_run, workflow_signal:name,
/// workflow_query:name).
/// Returns None if payload is not valid JSON or has no handler field, or value is
/// transport-only ("call"/"cast").
pub(crate) fn try_msg_type_from_payload(payload: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(payload).ok()?;
    let take_str = |key: &str| -> Option<String> {
        value
            .get(key)
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
    };
    for key in ["message_type", "op", "msg_type"] {
        if let Some(s) = take_str(key) {
            if !s.is_empty() && !s.eq_ignore_ascii_case("call") && !s.eq_ignore_ascii_case("cast") {
                return Some(s);
            }
        }
    }
    None
}

/// Whether `message` is the node's reminder dispatcher delivering a due durable alarm, which is
/// stored as the reserved reminder [`plexspaces_wasm_runtime::ALARM`].
fn is_alarm_fired(message: &Message) -> bool {
    message.message_type == "ReminderFired"
        && message
            .headers
            .get("reminder_name")
            .is_some_and(|name| name == plexspaces_wasm_runtime::ALARM)
}

/// Parses the optional behavior_kind string of a ChildSpec to a BehaviorType for logging.
fn parse_behavior_kind(s: Option<&str>) -> plexspaces_actor::BehaviorType {
    match s.map(str::trim) {
        Some("GenEvent") | Some("EventHandler") | Some("eventhandler") | Some("event") => {
            plexspaces_actor::BehaviorType::GenEvent
        }
        Some("GenServer") | Some("genserver") => plexspaces_actor::BehaviorType::GenServer,
        Some("GenStateMachine") | Some("GenFSM") | Some("fsm") => {
            plexspaces_actor::BehaviorType::GenStateMachine
        }
        Some("Workflow") | Some("workflow") => plexspaces_actor::BehaviorType::Workflow,
        _ => plexspaces_actor::BehaviorType::GenServer,
    }
}

/// The type the WASM dispatch sees: the alarm marker, the payload's `msg_type`, the
/// `X-Message-Type` header, the envelope type, else "cast".
fn dispatch_message_type(message: &Message, is_alarm: bool) -> String {
    let message_type: String = if is_alarm {
        plexspaces_wasm_runtime::ALARM.to_string()
    } else {
        try_msg_type_from_payload(&message.payload)
            .or_else(|| {
                message
                    .headers
                    .get("x-message-type")
                    .or_else(|| message.headers.get("X-Message-Type"))
                    .cloned()
            })
            .unwrap_or_else(|| message.message_type.clone())
    };
    if message_type.is_empty() {
        "cast".to_string()
    } else {
        message_type
    }
}

/// The actor id replies are sent from: the context's own ref, else the message receiver.
fn reply_actor_id(
    ctx: &plexspaces_actor::ActorContext,
    message: &Message,
) -> Result<ActorId, BehaviorError> {
    // Get current actor ID from context self_ref or message receiver_id
    ctx.self_ref()
        .map(|r| r.id().clone())
        .or_else(|| ActorId::from_canonical(&message.receiver_id).ok())
        .ok_or_else(|| {
            BehaviorError::ProcessingError(format!(
                "reply path requires canonical receiver actor id, got '{}'",
                message.receiver_id
            ))
        })
}

/// Sends the guest's response back to the asker when the message carries a sender and a
/// correlation id; a plain tell or fire-and-forget gets no reply.
async fn send_success_reply(
    ctx: &plexspaces_actor::ActorContext,
    message: &Message,
    response: Vec<u8>,
) -> Result<(), BehaviorError> {
    let message_id = &message.id;
    // Send reply for ask (call) messages:
    // Use ctx.send_reply() which routes reply to the temp sender via ActorService
    if !message.sender_id.is_empty() && !message.correlation_id.is_empty() {
        let reply_id = format!("res-{}", ulid::Ulid::new());
        let reply_message = Message {
            id: reply_id.clone(),
            payload: response,
            message_type: "reply".to_string(),
            ..Default::default()
        };

        let current_actor_id = reply_actor_id(ctx, message)?;

        // Trace reply: log reply message-id (res-), recipient = temp sender
        tracing::info!(
            request_id = %message_id,
            reply_id = %reply_id,
            reply_to = %message.sender_id,
            from_actor = %current_actor_id,
            correlation_id = %message.correlation_id,
            response_len = reply_message.payload.len(),
            "WasmActor handle_message: sending reply to temp sender"
        );
        if let Err(e) = ctx
            .send_reply(
                Some(message.correlation_id.as_str()),
                &message.sender_id,
                current_actor_id,
                reply_message,
            )
            .await
        {
            tracing::error!(
                request_id = %message_id,
                reply_id = %reply_id,
                reply_to = %message.sender_id,
                correlation_id = %message.correlation_id,
                error = %e,
                "WasmActor handle_message: failed to send reply"
            );
        }
    } else if !message.sender_id.is_empty() {
        tracing::trace!(message_id = %message_id, "WasmActor: tell message (no correlation_id)");
    } else {
        tracing::trace!(message_id = %message_id, "WasmActor: fire-and-forget (no sender_id)");
    }
    Ok(())
}

/// Sends an error reply to an asker whose WASM call failed, so it does not wait for a
/// timeout; does nothing for tells or when the actor id cannot be resolved.
async fn send_error_reply<E: std::fmt::Display + Sync>(
    ctx: &plexspaces_actor::ActorContext,
    message: &Message,
    e: &E,
) {
    if !message.sender_id.is_empty() && !message.correlation_id.is_empty() {
        let error_payload = serde_json::json!({
            "success": false,
            "error": format!("WASM handle_message failed: {}", e),
        });
        let reply_message = Message {
            id: format!("res-{}", ulid::Ulid::new()),
            payload: serde_json::to_vec(&error_payload).unwrap_or_default(),
            message_type: "error_reply".to_string(),
            ..Default::default()
        };

        if let Ok(actor_id) = reply_actor_id(ctx, message) {
            let correlation_id = Some(message.correlation_id.as_str());
            let _ = ctx
                .send_reply(correlation_id, &message.sender_id, actor_id, reply_message)
                .await;
        }
    }
}

/// The behavior error of a failed guest call: a poisoned instance is restarted, any other
/// failure is a plain processing error that leaves the instance running.
fn behavior_error_of(e: &plexspaces_wasm_runtime::WasmError) -> BehaviorError {
    let failure = format!("WASM handle_message failed: {e}");
    if e.poisons_instance() {
        BehaviorError::InstancePoisoned(failure)
    } else {
        BehaviorError::ProcessingError(failure)
    }
}

/// The future a behavior-registry constructor returns for one activation.
type BehaviorFuture = std::pin::Pin<
    Box<
        dyn std::future::Future<
                Output = Result<
                    Box<dyn plexspaces_actor::actor_types::Actor>,
                    plexspaces_actor::BehaviorFactoryError,
                >,
            > + Send,
    >,
>;

/// Groups the children's spawn specs by behavior class (`actor_type`).
fn group_spawn_specs_by_class(
    child_specs: &[&plexspaces_proto::supervision::v1::ChildSpec],
    namespace: &str,
    tenant_id: &str,
) -> std::collections::HashMap<String, Vec<plexspaces_proto::actor::v1::ActorSpawnSpec>> {
    let mut by_class: std::collections::HashMap<
        String,
        Vec<plexspaces_proto::actor::v1::ActorSpawnSpec>,
    > = std::collections::HashMap::new();
    for spawn_spec in child_specs
        .iter()
        .filter_map(|child| child_spawn_spec(child, namespace, tenant_id))
    {
        let class = spawn_spec
            .identity
            .as_ref()
            .map(|i| i.actor_type.clone())
            .unwrap_or_default();
        by_class.entry(class).or_default().push(spawn_spec);
    }
    by_class
}

/// Picks the spawn spec of a behavior class for one activation: the only one, else the one
/// matching the `role` of the init payload.
fn select_spawn_spec(
    specs: &[plexspaces_proto::actor::v1::ActorSpawnSpec],
    initial_state: &[u8],
    name_for_error: &str,
) -> Result<plexspaces_proto::actor::v1::ActorSpawnSpec, plexspaces_actor::BehaviorFactoryError> {
    use plexspaces_actor::BehaviorFactoryError;

    // Dispatch to the right spec by matching role from the payload.
    // wasm_init_payload always includes role so multi-spec behavior classes
    // (e.g. "abstractions" + "ephemeral" sharing a class) resolve correctly.
    let payload_role = serde_json::from_slice::<serde_json::Value>(initial_state)
        .ok()
        .and_then(|v| {
            v.get("role")
                .and_then(|n| n.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });

    if specs.len() == 1 {
        return Ok(specs[0].clone());
    }
    let role = payload_role.ok_or_else(|| {
        BehaviorFactoryError::CreationFailed(
            name_for_error.to_string(),
            format!(
                "Ambiguous behavior class '{}' across {} specs; role is required in init payload",
                name_for_error,
                specs.len()
            ),
        )
    })?;
    specs
        .iter()
        .find(|s| {
            if !s.role.is_empty() {
                s.role == role
            } else {
                s.identity
                    .as_ref()
                    .map(|id| id.name == role)
                    .unwrap_or(false)
            }
        })
        .cloned()
        .ok_or_else(|| {
            BehaviorFactoryError::CreationFailed(
                name_for_error.to_string(),
                format!(
                    "No spec for behavior class '{}' matches role '{}'",
                    name_for_error, role
                ),
            )
        })
}

/// The `actor_id` that `wasm_init_payload` injects at activation; empty when absent.
fn init_payload_actor_id(initial_state: &[u8]) -> String {
    serde_json::from_slice::<serde_json::Value>(initial_state)
        .ok()
        .and_then(|v| {
            v.get("actor_id")
                .and_then(|id| id.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_default()
}

/// Wraps a created WASM instance in the actor behavior the registry hands out.
async fn wasm_actor_behavior(
    instance: Arc<WasmInstance>,
    spec: &plexspaces_proto::actor::v1::ActorSpawnSpec,
) -> Box<dyn plexspaces_actor::actor_types::Actor> {
    let wasm_dispatch_type = spec
        .identity
        .as_ref()
        .map(|i| i.actor_type.clone())
        .unwrap_or_default();
    let is_replaying = instance.host_functions().await.is_replaying.clone();
    Box::new(WasmActorBehavior {
        instance,
        actor_type: wasm_dispatch_type,
        behavior_kind: parse_behavior_kind(if spec.behavior_kind.is_empty() {
            None
        } else {
            Some(spec.behavior_kind.as_str())
        }),
        is_replaying,
    })
}

/// Builds the supervisor's worker specs of a WASM application's declared children.
struct WasmWorkers {
    node: Arc<dyn ApplicationNode>,
    scope: ChildBuildScope,
}

impl WorkerSpecs for WasmWorkers {
    fn worker_spec(
        &self,
        child: &plexspaces_proto::supervision::v1::ChildSpec,
    ) -> Result<ActorChildSpec, ApplicationError> {
        WasmApplication::create_wasm_actor_child_spec(self.node.clone(), child, self.scope.clone())
    }
}

/// The node's durability services a guest reaches through its host functions: the journal behind
/// the durability facet, alarms and the guest's own event log, and the wake handle of the
/// reminder service that a newly stored alarm raises. Either is absent on a node that runs
/// without it.
///
/// Injected by the node when it builds the application service (the application crate cannot
/// reach the node's services any other way), so the guest, the facet and the alarms share one
/// backend and one scope check instead of each opening a database.
#[derive(Clone, Default)]
pub struct GuestDurability {
    /// The node's journal storage.
    pub journal_storage: Option<Arc<dyn plexspaces_journaling::JournalStorage + Send + Sync>>,
    /// Raised to make the reminder service poll now instead of at its next tick.
    pub reminder_wake: Option<Arc<tokio::sync::Notify>>,
}

/// What building any child of one application shares: runtime, module and tenant scope.
#[derive(Clone)]
struct ChildBuildScope {
    runtime: Arc<WasmRuntime>,
    module_hash: String,
    tenant_id: String,
    namespace: String,
    timer_pool: Arc<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    grant: AppGrant,
    durability: GuestDurability,
}

/// Registers the child's name-to-class definition with the virtual actor manager, so named
/// singleton children resolve through `/api/v1/actors/{namespace}/{role}`.
async fn register_child_definition(
    service_locator: &Arc<dyn plexspaces_actor::ServiceLocator>,
    actor: &plexspaces_actor::ActorInstance,
    child_spec: &plexspaces_proto::supervision::v1::ChildSpec,
    namespace: &str,
    tenant_id: &str,
) {
    let config_for_type = actor.context().config.as_deref().cloned();
    let Some(manager) = service_locator.virtual_actor_manager().await else {
        return;
    };
    let mut definition = child_build_spec(child_spec, namespace, tenant_id);
    definition.config = config_for_type;
    let _ = plexspaces_actor::register_virtual_actor_definition(&manager, definition).await;
}

/// Logs the one-line summary of an initialized WASM actor child.
fn log_child_initialized(
    actor_id: &str,
    identity: &plexspaces_proto::common::v1::ActorIdentity,
    child_spec: &plexspaces_proto::supervision::v1::ChildSpec,
    module_hash: &str,
) {
    let args_keys = if child_spec.args.is_empty() {
        "none".to_string()
    } else {
        let mut keys: Vec<&str> = child_spec.args.keys().map(String::as_str).collect();
        keys.sort_unstable();
        keys.join(", ")
    };
    tracing::info!(
        actor_id = %actor_id,
        child_name = %identity.name,
        actor_type = %identity.actor_type,
        child_role = %child_spec.role,
        behavior_kind = %child_spec.behavior_kind.as_deref().unwrap_or("unknown"),
        configured_facets = child_spec.facets.len(),
        binding_type = "SimpleActor",
        wasm_module_hash = %module_hash,
        args_keys = %args_keys,
        "WASM actor child initialized"
    );
}

/// The actor's reference from its mailbox and the node's registry.
fn local_actor_ref(
    actor: &plexspaces_actor::ActorInstance,
    registry: Arc<plexspaces_actor::ActorRegistry>,
) -> plexspaces_actor::ActorRef {
    let normalized_id = actor.id().clone();
    let tenant = actor.context().tenant_id.clone();
    let ns = actor.context().namespace.clone();
    plexspaces_actor::ActorRef::local(
        normalized_id,
        tenant,
        ns,
        actor.mailbox().clone(),
        registry,
        plexspaces_proto::actor::v1::ActorVisibility::ActorVisibilityPublic,
    )
}

/// Decodes the protobuf `SupervisorSpec` a guest returned; an empty reply means the module
/// defines no supervisor tree.
fn decode_supervisor_spec(spec_bytes: &[u8]) -> Result<Option<SupervisorSpec>, ApplicationError> {
    // Empty is how a module without a tree answers (no export, or a null result)
    if spec_bytes.is_empty() {
        return Ok(None);
    }

    // Bytes that are not a SupervisorSpec are a defect of the module, not "no tree"
    let supervisor_spec = SupervisorSpec::decode(spec_bytes).map_err(|e| {
        ApplicationError::ConfigError(format!("Failed to parse SupervisorSpec protobuf: {}", e))
    })?;

    Ok(Some(supervisor_spec))
}

/// WASM actor behavior that wraps a WasmInstance
///
/// Bridges between the actor system and WASM instances, forwarding messages
/// to the WASM module's handle_message function.
///
/// ## Design
/// - Wraps a WasmInstance (which holds the WASM module and state)
/// - Forwards handle_message calls to WASM instance
/// - Handles serialization/deserialization of messages
struct WasmActorBehavior {
    instance: Arc<WasmInstance>,
    actor_type: String,
    behavior_kind: plexspaces_actor::BehaviorType,
    is_replaying: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait]
impl Actor for WasmActorBehavior {
    async fn handle_message(
        &mut self,
        ctx: &plexspaces_actor::ActorContext,
        message: Message,
    ) -> Result<(), BehaviorError> {
        // Extract message details. "from" is only for WASM actor context (who sent the message).
        // Reply is sent only when message.sender_id is non-empty (see below); we never default
        // sender_id for reply.
        let from = if message.sender_id.is_empty() {
            ""
        } else {
            message.sender_id.as_str()
        };

        // A due durable alarm is delivered by the node's reminder dispatcher as a `ReminderFired`
        // for the reserved reminder; guests get the alarm message type with no payload, exactly
        // as from the in-process alarm timer.
        let is_alarm = is_alarm_fired(&message);

        // Determine message type for WASM dispatch (handler name or transport):
        // 1. Application msg_type from JSON payload (e.g. "ingest") so SDK can dispatch
        // 2. X-Message-Type header (from HTTP gateway)
        // 3. Envelope message_type ("cast"/"call") - POST=cast (tell), GET/ask=call
        // 4. Default "cast" so tell-style POST delivery remains fire-and-forget
        let message_type = dispatch_message_type(&message, is_alarm);

        // Use message payload directly (an alarm carries none)
        let payload = if is_alarm {
            Vec::new()
        } else {
            message.payload.clone()
        };

        // Clone Arc before await to ensure Send
        let instance = self.instance.clone();
        let message_id = message.id.clone();
        let payload_len = message.payload.len();

        // Single prominent line for observability: actor invoked, op, payload size
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(
                actor_id = %message.receiver_id,
                op = %message_type,
                payload_len = payload_len,
                message_id = %message_id,
                "WasmActor invoked"
            );
        }
        // The guest's side-effect calls journal through this message's recorder until the scope
        // ends (the facet's recorder is per actor, the open message is per call).
        let host_functions = instance.host_functions().await;
        let _effects = host_functions
            .guest_journal()
            .enter_message(ctx.side_effect_recorder());
        match instance
            .handle_message_with_id(from, message_type.as_str(), payload, &message_id)
            .await
        {
            Ok(response) => {
                send_success_reply(ctx, &message, response).await?;
                Ok(())
            }
            Err(e) => {
                tracing::warn!(
                    message_id = %message_id,
                    error = %e,
                    "WasmActor handle_message: WASM call failed"
                );
                // Send error reply so callers don't timeout waiting for a response
                // that will never come. Without this, ask() callers silently wait
                // until timeout — hiding the real error.
                send_error_reply(ctx, &message, &e).await;
                Err(behavior_error_of(&e))
            }
        }
    }

    fn behavior_type(&self) -> BehaviorType {
        // Return custom behavior type with actor_type name for dashboard grouping
        BehaviorType::Custom(self.actor_type.clone())
    }

    fn behavior_kind(&self) -> BehaviorType {
        self.behavior_kind.clone()
    }

    fn replay_signal(&self) -> Option<std::sync::Arc<std::sync::atomic::AtomicBool>> {
        Some(self.is_replaying.clone())
    }

    async fn terminate(
        &mut self,
        _ctx: &plexspaces_actor::ActorContext,
        _reason: &plexspaces_actor::ExitReason,
    ) -> Result<(), plexspaces_actor::ActorError> {
        self.instance.release_monitors().await;
        Ok(())
    }

    async fn capture_checkpoint_state(
        &mut self,
        _ctx: &plexspaces_actor::ActorContext,
    ) -> Result<Option<Vec<u8>>, plexspaces_actor::ActorError> {
        let state = self
            .instance
            .get_state_component()
            .await
            .map_err(|e| plexspaces_actor::ActorError::BehaviorError(e.to_string()))?;
        Ok(Some(state))
    }

    async fn restore_checkpoint_state(
        &mut self,
        _ctx: &plexspaces_actor::ActorContext,
        state_data: &[u8],
    ) -> Result<bool, plexspaces_actor::ActorError> {
        self.instance
            .set_state_component(state_data)
            .await
            .map_err(|e| plexspaces_actor::ActorError::BehaviorError(e.to_string()))?;
        Ok(true)
    }
}

/// Events a supervisor-event subscriber may fall behind before it loses the oldest.
pub const SUPERVISOR_EVENT_BUFFER: usize = 256;

/// WASM-based application implementation
///
/// Loads supervisor tree from WASM module and initializes actors.
/// Follows the simplification principle: WASM = actor implementation,
/// framework provides infrastructure.
pub struct WasmApplication {
    /// The application's one identity: the deployment request's id. It is the registry key, the
    /// namespace, the owner of the behavior classes and what `name()` returns.
    application_id: String,
    /// Application version
    version: String,
    /// WASM module hash (content-addressed)
    module_hash: String,
    /// WASM runtime for instantiating actors
    runtime: Arc<WasmRuntime>,
    /// Deployment service for module management
    _deployment_service: Arc<WasmDeploymentService>,
    /// Whether the application is running
    is_running: Arc<RwLock<bool>>,
    /// Application specification (if available)
    spec: Option<ApplicationSpec>,
    /// Spawned actor IDs (for graceful shutdown)
    spawned_actor_ids: Arc<RwLock<Vec<String>>>,
    /// Actor IDs most recently stopped during shutdown, retained for undeploy cleanup.
    last_stopped_actor_ids: Arc<RwLock<Vec<String>>>,
    /// Node reference for stopping actors
    node: Arc<RwLock<Option<Arc<dyn ApplicationNode>>>>,
    /// Root supervisor for actor management and restart
    root_supervisor: crate::root_slot::RootSlot,
    /// Fan-out of the root supervisor's events; the sender outlives the tree, so a subscriber
    /// can attach before `start`.
    supervisor_events:
        tokio::sync::broadcast::Sender<plexspaces_proto::supervision::v1::SupervisorEvent>,
    /// The task that fans the running tree's events out; ended with the tree.
    supervisor_events_task: std::sync::Mutex<Option<tokio::task::AbortHandle>>,
    /// Tenant ID from API request (for actor spawning)
    tenant_id: Arc<RwLock<String>>,
    /// Namespace from API request (for actor spawning)
    namespace: Arc<RwLock<String>>,
    /// Shared send_after timer pool for all actors in this application.
    /// All timers across all actor instances register here so undeploy can bulk-cancel them.
    shared_timer_pool: Arc<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    /// The node's journal and reminder wake handed to every guest instance.
    durability: GuestDurability,
}

impl WasmApplication {
    /// Create new WASM application from deployed module
    pub fn new(
        application_id: String,
        version: String,
        module_hash: String,
        runtime: Arc<WasmRuntime>,
        spec: Option<ApplicationSpec>,
    ) -> Self {
        let deployment_service = Arc::new(WasmDeploymentService::new(runtime.clone()));
        Self {
            application_id,
            version,
            module_hash,
            runtime,
            _deployment_service: deployment_service,
            is_running: Arc::new(RwLock::new(false)),
            root_supervisor: crate::root_slot::RootSlot::default(),
            supervisor_events: tokio::sync::broadcast::channel(SUPERVISOR_EVENT_BUFFER).0,
            supervisor_events_task: std::sync::Mutex::new(None),
            spec,
            spawned_actor_ids: Arc::new(RwLock::new(Vec::new())),
            last_stopped_actor_ids: Arc::new(RwLock::new(Vec::new())),
            shared_timer_pool: Arc::new(std::sync::Mutex::new(Vec::new())),
            node: Arc::new(RwLock::new(None)),
            tenant_id: Arc::new(RwLock::new(String::new())),
            namespace: Arc::new(RwLock::new(String::new())),
            durability: GuestDurability::default(),
        }
    }

    /// Hands the node's durability services to the guest instances of this application.
    pub fn with_durability(mut self, durability: GuestDurability) -> Self {
        self.durability = durability;
        self
    }

    /// Subscribes to the events of the application's root supervisor (child restarts, failed
    /// restarts, exhausted budgets).
    ///
    /// The stream is a broadcast: a subscriber that falls more than [`SUPERVISOR_EVENT_BUFFER`]
    /// events behind loses the oldest ones (`RecvError::Lagged`) rather than slowing the
    /// supervisor, which publishes without waiting. Events published before subscribing are not
    /// replayed. Events stay inside this application's tree (one tenant); no service forwards
    /// them to another application or tenant, and their reasons can carry crash text.
    pub fn subscribe_supervisor_events(
        &self,
    ) -> tokio::sync::broadcast::Receiver<plexspaces_proto::supervision::v1::SupervisorEvent> {
        self.supervisor_events.subscribe()
    }

    /// Installs the abort handle of the running fan-out task (or none), aborting the previous one.
    fn replace_fan_out(&self, next: Option<tokio::task::AbortHandle>) {
        let mut task = self
            .supervisor_events_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::mem::replace(&mut *task, next);
        if let Some(previous) = previous {
            previous.abort();
        }
    }

    /// The root supervisor's children with their restart counts; empty before the tree starts.
    pub async fn supervised_children(&self) -> Vec<plexspaces_proto::supervision::v1::ChildInfo> {
        match self.root_supervisor.get() {
            Some(supervisor) => supervisor.which_children().await,
            None => Vec::new(),
        }
    }

    /// Get application ID (from deployment request)
    pub fn application_id(&self) -> &str {
        &self.application_id
    }

    /// Get module hash
    pub fn module_hash(&self) -> &str {
        &self.module_hash
    }

    /// Get application specification
    pub fn spec(&self) -> Option<&ApplicationSpec> {
        self.spec.as_ref()
    }

    /// Names of the service links the application declared in `required_service_links`.
    ///
    /// The only links its actors' `http-fetch` may use; an application without a spec, or one
    /// that declares none, may use no link.
    fn allowed_service_links(&self) -> std::collections::HashSet<String> {
        self.spec
            .as_ref()
            .map(|spec| {
                spec.required_service_links
                    .iter()
                    .map(|requirement| requirement.link_name.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The extra namespaces the application declared in `allowed_namespaces`.
    ///
    /// Besides its own namespace, the only namespaces its actors may address; an application
    /// without a spec, or one that declares none, is confined to its own namespace.
    pub fn allowed_namespaces(&self) -> Vec<String> {
        self.spec
            .as_ref()
            .map(|spec| spec.allowed_namespaces.clone())
            .unwrap_or_default()
    }

    /// Everything the application declared that its guest code may reach beyond itself: the
    /// one value every spawn path hands to the runtime.
    pub fn grant(&self) -> AppGrant {
        AppGrant {
            allowed_service_links: self.allowed_service_links(),
            allowed_namespaces: self.allowed_namespaces(),
        }
    }

    /// Get environment variables from application spec
    ///
    /// Returns the environment variables defined in the ApplicationSpec (if available).
    /// Applications can use these during start() to configure themselves.
    pub fn env(&self) -> std::collections::HashMap<String, String> {
        self.spec
            .as_ref()
            .map(|spec| spec.env.clone())
            .unwrap_or_default()
    }

    /// Set tenant_id and namespace from API request.
    ///
    /// Called by ApplicationManager before start() to set tenant_id/namespace from API request.
    /// These values are used when spawning actors, which always receive canonical ActorIds.
    ///
    /// ## Errors
    /// `ConfigError` when `tenant_id` is empty: every deployment belongs to a tenant, so an
    /// application without one never starts.
    ///
    /// ## Panics
    /// Debug-asserts that namespace is non-empty (required for WASM deployment).
    pub async fn set_tenant_namespace(
        &self,
        tenant_id: String,
        namespace: String,
    ) -> Result<(), ApplicationError> {
        if tenant_id.is_empty() {
            return Err(ApplicationError::ConfigError(format!(
                "application '{}' needs a tenant to deploy under",
                self.application_id
            )));
        }
        debug_assert!(
            !namespace.is_empty(),
            "namespace must not be empty for WASM deployment"
        );
        if namespace.is_empty() {
            tracing::warn!(
                application = %self.application_id,
                "set_tenant_namespace called with empty namespace - actor ID format will be degraded"
            );
        }
        *self.tenant_id.write().await = tenant_id;
        *self.namespace.write().await = namespace;
        Ok(())
    }

    /// The shared build inputs of this application's children in the given scope.
    fn child_build_scope(&self, tenant_id: String, namespace: String) -> ChildBuildScope {
        ChildBuildScope {
            runtime: self.runtime.clone(),
            module_hash: self.module_hash.clone(),
            tenant_id,
            namespace,
            timer_pool: self.shared_timer_pool.clone(),
            grant: self.grant(),
            durability: self.durability.clone(),
        }
    }

    /// The tenant and namespace set at registration.
    ///
    /// # Errors
    /// `ConfigError` when no tenant was set, i.e. the application was started without being
    /// registered under one.
    async fn deploy_scope(&self) -> Result<(String, String), ApplicationError> {
        let tenant_id = self.tenant_id.read().await.clone();
        if tenant_id.is_empty() {
            return Err(ApplicationError::ConfigError(format!(
                "application '{}' has no tenant; register it with a request context first",
                self.application_id
            )));
        }
        Ok((tenant_id, self.namespace.read().await.clone()))
    }

    /// Create a WASM instance for behavior registration
    ///
    /// Extracts WASM instance creation logic for reuse in behavior registration.
    /// Creates a WASM instance with all required services wired up.
    async fn create_wasm_instance_for_behavior(
        node: Arc<dyn ApplicationNode>,
        spec: &plexspaces_proto::actor::v1::ActorSpawnSpec,
        scope: ChildBuildScope,
        actor_id: &str,
        init_payload: &[u8],
    ) -> Result<Arc<WasmInstance>, ApplicationError> {
        let ChildBuildScope {
            runtime,
            module_hash,
            tenant_id,
            namespace: default_namespace,
            timer_pool: shared_timer_pool,
            grant,
            durability,
        } = scope;
        let module_hash = module_hash.as_str();
        // Get ServiceLocator from node
        let service_locator = node.service_locator().ok_or_else(|| {
            ApplicationError::StartupFailed("ServiceLocator not available".to_string())
        })?;

        let module = Self::resolve_behavior_module(&runtime, module_hash).await?;

        // Wire up all services (reused from build_wasm_actor)
        let channel_service = Self::behavior_channel_service(&service_locator).await?;

        let tuplespace_provider =
            Self::behavior_tuplespace(&service_locator, &tenant_id, &default_namespace).await;
        let object_registry = service_locator.get_object_registry().await;
        let lock_manager = service_locator.get_lock_manager().await;
        let journal_storage = durability
            .journal_storage
            .map(|storage| storage as Arc<dyn plexspaces_journaling::JournalStorage>);
        let blob_service = node.blob_service().await;
        // KeyValueStore is needed for kv_get/kv_put
        let keyvalue_store = service_locator.get_keyvalue_store().await;
        let process_group_registry = Self::behavior_process_groups(&service_locator).await;

        let wasm_config = Self::behavior_wasm_config(
            &service_locator,
            spec,
            shared_timer_pool,
            tenant_id.clone(),
            default_namespace,
            grant.clone(),
            durability.reminder_wake,
        )
        .await;
        let message_sender =
            Self::behavior_message_sender(&service_locator, tenant_id, grant).await;

        // init_payload is already the full wasm_init_payload — actor_id, args, role, etc.
        // Pass it directly so the WASM guest's init() sees the canonical payload.
        let outbound_http_client = match service_locator.get_clients_manager().await {
            Some(clients) => clients.outbound_http_client().await,
            None => None,
        };
        let elastic_pool_service = service_locator.get_elastic_pool_service().await;

        let parsed_actor_id = plexspaces_actor::ActorId::from_canonical(actor_id).map_err(|e| {
            ApplicationError::StartupFailed(format!("invalid actor id '{actor_id}': {e}"))
        })?;
        let instance = runtime
            .instantiate(
                module,
                parsed_actor_id,
                init_payload,
                wasm_config,
                Some(channel_service),
                message_sender,
                tuplespace_provider,
                keyvalue_store,
                process_group_registry,
                lock_manager,
                object_registry,
                journal_storage,
                blob_service,
                elastic_pool_service,
                outbound_http_client,
            )
            .await
            .map_err(|e| {
                ApplicationError::StartupFailed(format!("WASM instantiation failed: {}", e))
            })?;
        Ok(Arc::new(instance))
    }

    /// The loaded WASM module of `module_hash`.
    async fn resolve_behavior_module(
        runtime: &WasmRuntime,
        module_hash: &str,
    ) -> Result<plexspaces_wasm_runtime::WasmModule, ApplicationError> {
        runtime.get_module(module_hash).await.ok_or_else(|| {
            ApplicationError::NotFound(format!("WASM module not found: {}", module_hash))
        })
    }

    /// The node-wide channel service. It isolates channels by the tenant/namespace the WASM
    /// host functions pass with every call (the instance's injected tenant, never the guest's).
    async fn behavior_channel_service(
        service_locator: &Arc<dyn plexspaces_actor::ServiceLocator>,
    ) -> Result<Arc<dyn plexspaces_actor::ChannelService>, ApplicationError> {
        service_locator.get_channel_service().await.ok_or_else(|| {
            ApplicationError::StartupFailed("ChannelService not registered on the node".to_string())
        })
    }

    /// The tuple-space provider of the deploy scope, if the node has a tuple-space factory.
    async fn behavior_tuplespace(
        service_locator: &Arc<dyn plexspaces_actor::ServiceLocator>,
        tenant_id: &str,
        default_namespace: &str,
    ) -> Option<Arc<dyn plexspaces_actor::TupleSpaceProvider>> {
        service_locator
            .get_tuplespace_factory()
            .await
            .map(|factory| factory.space(tenant_id, default_namespace) as _)
    }

    /// The ProcessGroupRegistry (registered during node startup from the shared KeyValueStore).
    async fn behavior_process_groups(
        service_locator: &Arc<dyn plexspaces_actor::ServiceLocator>,
    ) -> Option<Arc<plexspaces_actor::process_groups::ProcessGroupRegistry>> {
        service_locator.get_process_group_registry().await
    }

    /// Builds the `WasmConfig` of a behavior instance from the spec's facets, the
    /// deploy scope and the node's identity.
    async fn behavior_wasm_config(
        service_locator: &Arc<dyn plexspaces_actor::ServiceLocator>,
        spec: &plexspaces_proto::actor::v1::ActorSpawnSpec,
        shared_timer_pool: Arc<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>,
        tenant_id: String,
        default_namespace: String,
        grant: AppGrant,
        reminder_wake: Option<Arc<tokio::sync::Notify>>,
    ) -> plexspaces_wasm_runtime::WasmConfig {
        // Without a node config both stay empty and a guest's application registration fails.
        let (node_id, node_grpc_address) = service_locator
            .get_node_config()
            .await
            .map(|c| (c.id.clone(), plexspaces_common::advertised_grpc_address(&c)))
            .unwrap_or_default();

        // Derive WasmConfig from spec.facets — durability enabled when spec carries a
        // durability facet.
        plexspaces_wasm_runtime::WasmConfig {
            durability_enabled: spec.facets.iter().any(|f| f.r#type == "durability"),
            shared_timer_pool: Some(shared_timer_pool),
            tenant_id,
            default_namespace,
            grant,
            node_id,
            node_grpc_address,
            reminder_wake,
            ..Default::default()
        }
    }

    /// Builds the `GuestMessageSender` for host.ask / host.tell, or `None` when the node
    /// has no actor service.
    async fn behavior_message_sender(
        service_locator: &Arc<dyn plexspaces_actor::ServiceLocator>,
        tenant_id: String,
        grant: AppGrant,
    ) -> Option<Arc<dyn plexspaces_wasm_runtime::GuestMessageSender>> {
        let actor_service = service_locator.get_actor_service().await?;
        Some(Arc::new(
            crate::wasm_message_sender::ActorServiceMessageSender::new(
                actor_service,
                service_locator.clone(),
                tenant_id,
                grant,
            ),
        ))
    }

    /// Register behaviors from supervisor tree in BehaviorRegistry
    ///
    /// Registers one `BehaviorRegistry` entry per distinct **behavior class** taken from
    /// `ChildSpec.actor_identity.actor_type` (proto field name; same string becomes the
    /// `actor_type` segment in the child’s deterministic [`ActorId`] and the factory lookup key).
    /// This is **not** OTP `behavior_kind` (`GenServer`, `GenEvent`, …); that lives in
    /// `behavior_kind`
    /// and is only for logging / spans inside `WasmActorBehavior`.
    ///
    /// ## Design
    /// - Walks the supervisor tree and collects `ChildSpec` entries for behavior registration
    /// - Registers each distinct behavior class string once
    /// - Behavior constructor creates WasmActorBehavior wrapping WASM instance
    /// - Works for both embedded (explicit registration) and WASM (auto-registration) apps
    /// - Reuses `create_wasm_instance_for_behavior` helper to avoid code duplication
    pub async fn register_behaviors_from_supervisor_tree(
        &self,
        node: Arc<dyn ApplicationNode>,
    ) -> Result<(), ApplicationError> {
        // A node without a service locator has no behavior registry: nothing can be spawned by
        // class name, so there is nothing to register.
        let Some(service_locator) = node.service_locator() else {
            tracing::debug!(
                application = %self.application_id,
                "No service locator on the node - skipping behavior registration"
            );
            return Ok(());
        };

        // The locator owns the one registry; every application registers into it.
        let Some(registry) = service_locator.get_behavior_registry().await else {
            return Err(ApplicationError::Other(format!(
                "The service locator has no behavior registry; cannot register the classes of application '{}'",
                self.application_id
            )));
        };

        let Some(supervisor_spec) = self.resolve_supervisor_spec().await? else {
            tracing::debug!(
                application = %self.application_id,
                "No supervisor tree found - skipping behavior registration"
            );
            return Ok(());
        };

        // Extract all ChildSpec entries recursively
        let mut child_specs = Vec::new();
        collect_child_specs(&supervisor_spec, &mut child_specs);

        // Namespace is required so spawned actors get canonical ActorIds scoped to the app.
        let namespace = self.namespace.read().await.clone();
        let tenant_id = self.tenant_id.read().await.clone();

        // Convert each ChildSpec to an ActorSpawnSpec so the BehaviorRegistry closure
        // captures a single, self-contained spawn spec rather than raw ChildSpec entries.
        let spawn_specs_by_behavior_class =
            group_spawn_specs_by_class(&child_specs, &namespace, &tenant_id);

        register_virtual_definitions(&service_locator, &child_specs, &namespace, &tenant_id)
            .await?;
        self.register_behavior_classes(
            &registry,
            node,
            spawn_specs_by_behavior_class,
            &namespace,
            &tenant_id,
        )
        .await?;

        if tracing::enabled!(tracing::Level::TRACE) {
            let behavior_classes: Vec<&str> = child_specs
                .iter()
                .filter_map(|c| c.actor_identity.as_ref().map(|i| i.actor_type.as_str()))
                .collect();
            tracing::trace!(
                application = %self.application_id,
                behavior_count = child_specs.len(),
                behavior_classes = ?behavior_classes,
                "Registered WASM behaviors from supervisor tree for ShardGroup support"
            );
        }

        Ok(())
    }

    /// The supervisor spec of the application: from its spec, else from the WASM module's
    /// `get_supervisor_tree` export. `None` when neither yields one.
    async fn resolve_supervisor_spec(&self) -> Result<Option<SupervisorSpec>, ApplicationError> {
        if let Some(spec) = &self.spec {
            return Ok(spec.supervisor.clone());
        }
        let Some(module) = self.runtime.get_module(&self.module_hash).await else {
            return Ok(None);
        };
        self.call_get_supervisor_tree(&module).await
    }

    /// Registers one behavior-registry entry per behavior class under the application's deploy
    /// scope; on any failure the application's earlier entries are removed.
    async fn register_behavior_classes(
        &self,
        registry: &plexspaces_actor::BehaviorRegistry,
        node: Arc<dyn ApplicationNode>,
        spawn_specs_by_behavior_class: std::collections::HashMap<
            String,
            Vec<plexspaces_proto::actor::v1::ActorSpawnSpec>,
        >,
        namespace: &str,
        tenant_id: &str,
    ) -> Result<(), ApplicationError> {
        // tenant-source: the application's deploy scope; it is the registry scope of its classes.
        let registry_scope = plexspaces_actor::RequestContext::new_without_auth(
            tenant_id.to_string(),
            namespace.to_string(),
        );
        for (behavior_class, behavior_spawn_specs) in spawn_specs_by_behavior_class {
            // Decision: the key is (tenant, namespace, class) and a second application is
            // refused, so one application's class is never reachable from another scope. The
            // instance takes tenant and namespace from the spawn scope; only the grant is the
            // owner's, which is the application the key belongs to. Rejected alternative: a
            // global duplicate-class refusal, which keeps a confused-deputy spawn by name.
            let constructor = self.behavior_constructor(
                node.clone(),
                behavior_class.clone(),
                behavior_spawn_specs,
            );
            let registered = registry
                .register(
                    &registry_scope,
                    &self.application_id,
                    behavior_class.clone(),
                    constructor,
                )
                .await;
            if let Err(e) = registered {
                // Leave no half-registered application behind.
                registry
                    .unregister_owner(&registry_scope, &self.application_id)
                    .await;
                return Err(ApplicationError::Other(format!(
                    "Cannot register behavior class '{}' of application '{}': {}",
                    behavior_class, self.application_id, e
                )));
            }
        }
        Ok(())
    }

    /// Builds the registry constructor of one behavior class: it picks the spawn spec, creates
    /// the WASM instance in the spawn scope and wraps it in a `WasmActorBehavior`.
    fn behavior_constructor(
        &self,
        node: Arc<dyn ApplicationNode>,
        behavior_class: String,
        specs: Vec<plexspaces_proto::actor::v1::ActorSpawnSpec>,
    ) -> impl Fn(&plexspaces_actor::RequestContext, &[u8]) -> BehaviorFuture + Send + Sync + 'static
    {
        use plexspaces_actor::BehaviorFactoryError;

        let runtime = self.runtime.clone();
        let module_hash = self.module_hash.clone();
        let shared_timer_pool = self.shared_timer_pool.clone();
        let grant = self.grant();
        let durability = self.durability.clone();
        move |spawn_scope: &plexspaces_actor::RequestContext, initial_state: &[u8]| {
            let rt = runtime.clone();
            let hash = module_hash.clone();
            let specs = specs.clone();
            let node_ref = node.clone();
            let name_for_error = behavior_class.clone();
            let initial_state = initial_state.to_vec();
            let timer_pool = shared_timer_pool.clone();
            let tenant_id_cap = spawn_scope.tenant_id().to_string();
            let namespace_cap = spawn_scope.namespace().to_string();
            let grant_cap = grant.clone();
            let durability_cap = durability.clone();

            Box::pin(async move {
                let spec = select_spawn_spec(&specs, &initial_state, &name_for_error)?;
                let actor_id = init_payload_actor_id(&initial_state);

                let scope = ChildBuildScope {
                    runtime: rt,
                    module_hash: hash,
                    tenant_id: tenant_id_cap,
                    namespace: namespace_cap,
                    timer_pool,
                    grant: grant_cap,
                    durability: durability_cap,
                };
                let instance = Self::create_wasm_instance_for_behavior(
                    node_ref,
                    &spec,
                    scope,
                    &actor_id,
                    &initial_state,
                )
                .await
                .map_err(|e| {
                    BehaviorFactoryError::CreationFailed(
                        name_for_error.clone(),
                        format!("Failed to create WASM instance: {}", e),
                    )
                })?;

                Ok(wasm_actor_behavior(instance, &spec).await)
            })
        }
    }

    /// Load supervisor tree OR spawn a simple actor
    ///
    /// Supervisors are OPTIONAL. This method:
    /// 1. If spec.supervisor is defined, use supervisor tree approach
    /// 2. Otherwise, spawn a simple WASM actor directly (no supervisor)
    async fn load_supervisor_tree_or_simple_actor(
        &self,
        node: Arc<dyn ApplicationNode>,
    ) -> Result<Vec<String>, ApplicationError> {
        // Strategy 1: Use spec.supervisor if available (config-based supervisor tree)
        if let Some(spec) = &self.spec {
            if spec.supervisor.is_some() {
                return self.load_supervisor_tree(node).await;
            }
        }

        // Strategy 2: No supervisor - spawn simple WASM actor directly
        tracing::info!(
            application = %self.application_id,
            module_hash = %self.module_hash,
            "No supervisor spec - spawning simple WASM actor directly"
        );

        if node.service_locator().is_none() {
            return Err(ApplicationError::StartupFailed(
                "ServiceLocator not available from node".to_string(),
            ));
        }

        self.spawn_simple_worker(node).await
    }

    /// Spawns the single leaf worker of an application without a supervisor spec and tracks it.
    async fn spawn_simple_worker(
        &self,
        node: Arc<dyn ApplicationNode>,
    ) -> Result<Vec<String>, ApplicationError> {
        // Tenant and namespace come from the request that registered the application; neither
        // falls back to node config.
        let (final_tenant_id, final_namespace) = self.deploy_scope().await?;

        // Leaf worker: behavior class is a slug derived from the app name (not `*Supervisor`,
        // which is reserved for the auto-created root supervisor in `initialize_supervisor_tree`).
        let worker_actor_type = wasm_worker_actor_type_from_application_name(&self.application_id);
        let worker_identity = plexspaces_proto::common::v1::ActorIdentity {
            name: self.application_id.clone(),
            actor_type: worker_actor_type.clone(),
        };
        // Create a simple ChildSpec for the actor
        use plexspaces_proto::supervision::v1::{ChildSpec, RestartPolicy};
        let child_spec = ChildSpec {
            actor_identity: Some(worker_identity),
            role: "worker".to_string(),
            restart: RestartPolicy::RestartPolicyPermanent as i32,
            ..Default::default()
        };

        // Spawn the WASM actor using the existing internal spawn method
        let scope = self.child_build_scope(final_tenant_id, final_namespace);
        match Self::spawn_worker_actor_internal(node.clone(), &child_spec, scope).await {
            Ok(spawned_actor_id) => {
                // Track the spawned actor
                let mut spawned = self.spawned_actor_ids.write().await;
                spawned.push(spawned_actor_id.clone());

                tracing::info!(
                    application = %self.application_id,
                    actor_id = %spawned_actor_id,
                    "Simple WASM actor spawned successfully"
                );

                Ok(vec![spawned_actor_id])
            }
            Err(e) => {
                tracing::error!(
                    application = %self.application_id,
                    actor_name = %self.application_id,
                    actor_type = %worker_actor_type,
                    error = %e,
                    "Failed to spawn simple WASM actor"
                );
                Err(e)
            }
        }
    }

    /// Load supervisor tree from WASM module (internal method)
    ///
    /// Extracts supervisor tree definition from WASM module and initializes
    /// actors according to the tree structure.
    ///
    /// ## Strategy
    /// 1. First, try to use `spec.supervisor` if available (config-based)
    /// 2. Otherwise, try to call WASM function `get_supervisor_tree()` to get tree from WASM
    /// 3. Parse SupervisorSpec and initialize actors recursively
    async fn load_supervisor_tree(
        &self,
        node: Arc<dyn ApplicationNode>,
    ) -> Result<Vec<String>, ApplicationError> {
        // Strategy 1: Use spec.supervisor if available (config-based)
        if let Some(spec) = &self.spec {
            if let Some(supervisor_spec) = &spec.supervisor {
                return self.initialize_supervisor_tree(node, supervisor_spec).await;
            }
        }

        // Strategy 2: Try to get supervisor tree from WASM function
        // Resolve module by hash and call get_supervisor_tree() function
        if let Some(module) = self.runtime.get_module(&self.module_hash).await {
            // Create a temporary instance to call get_supervisor_tree()
            // Function signature: get_supervisor_tree() -> (ptr: i32, len: i32)
            // Returns protobuf-encoded SupervisorSpec in WASM memory
            match self.call_get_supervisor_tree(&module).await? {
                Some(supervisor_spec) => {
                    return self
                        .initialize_supervisor_tree(node, &supervisor_spec)
                        .await;
                }
                None => {
                    // Normal for a simple module: no tree, an empty one is started
                    if tracing::enabled!(tracing::Level::DEBUG) {
                        tracing::debug!(
                            application = %self.application_id,
                            module_hash = %self.module_hash,
                            "WASM module declares no supervisor tree"
                        );
                    }
                }
            }
        } else {
            return Err(ApplicationError::StartupFailed(format!(
                "WASM module '{}' is not loaded in the runtime",
                self.module_hash
            )));
        }

        // Fallback: Return empty list if no spec.supervisor AND no WASM function
        // This should not happen in normal flow - HTTP deployment creates default supervisor
        // Log warning to help debug if this path is reached
        tracing::warn!(
            application = %self.application_id,
            module_hash = %self.module_hash,
            has_spec = self.spec.is_some(),
            spec_has_supervisor =
                self.spec.as_ref().map(|s| s.supervisor.is_some()).unwrap_or(false),
            "No supervisor tree found - this is unexpected for HTTP deployments. \
             Check that ApplicationSpec.supervisor is being passed through correctly."
        );
        Ok(Vec::new())
    }

    /// Initialize actors from supervisor tree specification
    ///
    /// Creates a Supervisor with the specified strategy and adds all children
    /// using `supervisor.add_child()` with proper factory functions for restart support.
    ///
    /// ## Design
    /// - Creates Supervisor with strategy from SupervisorSpec
    /// - For each child, creates a ChildSpec with a factory function
    /// - Factory function captures all context needed to recreate WASM actors
    /// - Calls `supervisor.add_child(spec)` for each child
    /// - Calls `supervisor.start()` to begin monitoring
    async fn initialize_supervisor_tree(
        &self,
        node: Arc<dyn ApplicationNode>,
        supervisor_spec: &SupervisorSpec,
    ) -> Result<Vec<String>, ApplicationError> {
        let service_locator = node.service_locator().ok_or_else(|| {
            ApplicationError::StartupFailed("ServiceLocator not available from node".to_string())
        })?;
        // The same shape and facet checks as a spec application, before any child starts.
        let limits = crate::child_spec_util::TreeLimits::from_config(
            service_locator
                .get_node_config()
                .await
                .and_then(|c| c.supervision_limits)
                .as_ref(),
        );
        crate::child_spec_util::validate_tree_shape(
            &self.application_id,
            supervisor_spec,
            &limits,
        )?;
        crate::child_spec_util::validate_declared_facets(&service_locator, supervisor_spec).await?;

        let (tenant_id, namespace) = self.deploy_scope().await?;
        // tenant-source: the application's own tenant and namespace set at registration.
        let scope = plexspaces_actor::RequestContext::new_without_auth(
            tenant_id.clone(),
            namespace.clone(),
        );
        let workers = WasmWorkers {
            node: node.clone(),
            scope: self.child_build_scope(tenant_id, namespace.clone()),
        };
        let assembly = TreeAssembly {
            application: &self.application_id,
            namespace: &namespace,
            node_id: node.id(),
            service_locator,
            scope,
            workers: &workers,
        };
        // Root supervisor: unique **instance name** (ULID) avoids colliding with user-declared
        // child `ActorIdentity.name` values; the behavior class is app-scoped.
        let root_id = ActorId::new(
            &ulid::Ulid::new().to_string(),
            &wasm_root_supervisor_actor_type_from_application_name(&self.application_id),
            &namespace,
            node.id(),
        )
        .map_err(|e| {
            ApplicationError::Other(format!(
                "Failed to construct supervisor actor ID for '{}': {}",
                self.application_id, e
            ))
        })?;
        let (root, event_rx) = assembly.new_supervisor(root_id, supervisor_spec).await?;
        // Installed before any child starts: a start that fails part-way leaves the tree where
        // `stop` (the manager's rollback) finds it.
        self.install_root_supervisor(root.clone(), event_rx).await;

        let mut actor_ids = Vec::new();
        let outcome = assembly
            .add_children(&root, supervisor_spec, &mut actor_ids)
            .await;
        self.spawned_actor_ids
            .write()
            .await
            .extend(actor_ids.iter().cloned());
        outcome?;

        tracing::debug!(
            application = %self.application_id,
            actor_count = actor_ids.len(),
            "Supervisor tree initialized successfully"
        );
        // NOTE: supervisor count is set by ApplicationManagerImpl::start() after this returns,
        // via tracked_supervisor_count_for_app(). Do NOT call update_supervisor_count() here —
        // start() holds applications.write() and calling back into the ApplicationManager would
        // cause a self-deadlock on that RwLock.
        Ok(actor_ids)
    }

    /// Publishes the root supervisor (`stop` finds it there) and starts the event fan-out.
    async fn install_root_supervisor(
        &self,
        supervisor: Supervisor,
        event_rx: tokio::sync::mpsc::Receiver<plexspaces_actor::SupervisorEvent>,
    ) {
        self.root_supervisor.install(supervisor);
        self.start_event_fan_out(event_rx);
    }

    /// Spawns the task that fans the supervisor's events out to the subscribers.
    fn start_event_fan_out(
        &self,
        mut event_rx: tokio::sync::mpsc::Receiver<plexspaces_actor::SupervisorEvent>,
    ) {
        // The supervisor hands out one receiver; this task owns it and fans the events out.
        let application_id = self.application_id.clone();
        let subscribers = self.supervisor_events.clone();
        let fan_out = tokio::spawn(async move {
            while let Some(event) = event_rx.recv().await {
                tracing::trace!(
                    application = %application_id,
                    event = ?event,
                    "Supervisor event received"
                );
                // No subscriber is not an error: nobody is watching.
                let _ = subscribers.send(event);
            }
        });
        self.replace_fan_out(Some(fan_out.abort_handle()));
    }

    /// Create a ChildSpec with factory function for WASM actor
    ///
    /// Creates an actor [`ActorChildSpec`] using `ChildSpec::worker(child_actor_id, start_fn)`
    /// with a factory function that can recreate WASM actors on restart.
    ///
    /// ## Design
    /// Uses unified `build_wasm_actor` helper that:
    /// - Wires up all services (TupleSpace, ObjectRegistry, etc.)
    /// - Returns unstarted (Actor, ActorRef)
    /// - Supervisor's add_child() calls actor.start()
    fn create_wasm_actor_child_spec(
        node: Arc<dyn ApplicationNode>,
        proto_child_spec: &plexspaces_proto::supervision::v1::ChildSpec,
        scope: ChildBuildScope,
    ) -> Result<ActorChildSpec, ApplicationError> {
        let node_id = node.id().to_string();
        let identity = crate::child_spec_util::require_child_identity(proto_child_spec)?;
        let instance_name = identity.name.as_str();
        let behavior_class = identity.actor_type.as_str();
        let actor_id_string = Self::build_supervised_actor_id(
            instance_name,
            behavior_class,
            &scope.namespace,
            &node_id,
        )?;
        let child_actor_id = ActorId::from_canonical(&actor_id_string).map_err(|e| {
            ApplicationError::ConfigError(format!(
                "Invalid supervised actor id '{}': {}",
                actor_id_string, e
            ))
        })?;

        let factory = Self::wasm_start_fn(node, proto_child_spec, scope);

        let restart = ProtoRestartPolicy::try_from(proto_child_spec.restart)
            .unwrap_or(ProtoRestartPolicy::RestartPolicyPermanent);

        let shutdown = Self::child_shutdown_spec(proto_child_spec, &child_actor_id)?;

        let spec = ActorChildSpec::worker(child_actor_id, factory)
            .with_restart(restart)
            .with_shutdown(shutdown)
            .with_facets(proto_child_spec.facets.clone());

        Ok(spec)
    }

    /// Builds the factory a supervisor calls to (re)create the WASM actor of a child; it
    /// captures everything `build_wasm_actor` needs.
    fn wasm_start_fn(
        node: Arc<dyn ApplicationNode>,
        proto_child_spec: &plexspaces_proto::supervision::v1::ChildSpec,
        scope: ChildBuildScope,
    ) -> plexspaces_actor::StartFn {
        let child_spec_clone = proto_child_spec.clone();

        // Create factory using runtime ChildSpec::worker(child_actor_id, start_fn)
        Arc::new(move || {
            let node = node.clone();
            let child_spec = child_spec_clone.clone();
            let scope = scope.clone();

            Box::pin(async move {
                // Use unified helper that builds Actor with all services
                let (actor, _) = Self::build_wasm_actor(node, &child_spec, scope)
                    .await
                    .map_err(|e| ActorError::BehaviorError(format!("Factory failed: {}", e)))?;

                Ok(StartedChild::Worker {
                    actor: Box::new(actor),
                })
            })
        })
    }

    /// The shutdown policy of a child: its declared timeout (validated), else wait forever.
    fn child_shutdown_spec(
        proto_child_spec: &plexspaces_proto::supervision::v1::ChildSpec,
        child_actor_id: &ActorId,
    ) -> Result<plexspaces_actor::child_spec::ShutdownSpec, ApplicationError> {
        Ok(if let Some(d) = &proto_child_spec.shutdown_timeout {
            let limit = plexspaces_common::release_config::shutdown_limit(d).map_err(|e| {
                ApplicationError::ConfigError(format!("child '{}': {e}", child_actor_id))
            })?;
            plexspaces_actor::child_spec::ShutdownSpec::from_duration(Some(limit))
        } else {
            plexspaces_actor::child_spec::ShutdownSpec::Infinity
        })
    }

    /// Deterministic canonical id of a declared child (see the comment inside).
    fn build_supervised_actor_id(
        instance_name: &str,
        behavior_class: &str,
        namespace: &str,
        node_id: &str,
    ) -> Result<String, ApplicationError> {
        // Deterministic canonical id: declaration `ActorIdentity.name` +
        // `actor_identity.actor_type`
        // (behavior class; same string used as `BehaviorRegistry` key) + deploy namespace + node.
        // ActorRegistry indexes the full canonical string; `ChildType` only drives supervision
        // restart/shutdown — it is not the registry identity. Root supervisor processes use a
        // fresh instance name (see `initialize_supervisor_tree`) so they do not collide with
        // configured child names.
        ActorId::new(instance_name, behavior_class, namespace, node_id)
            .map(|id| id.to_string())
            .map_err(|e| {
                ApplicationError::ConfigError(format!(
                    "Invalid supervised actor id for '{instance_name}' of class \
                     '{behavior_class}' in namespace '{namespace}': {e}"
                ))
            })
    }

    /// The requested actor id of a child (string and parsed form), derived from its identity
    /// so the WASM host init payload matches spawn-spec-driven activation.
    fn requested_child_actor_id(
        identity: &plexspaces_proto::common::v1::ActorIdentity,
        namespace: &str,
        node_id: &str,
    ) -> Result<(String, ActorId), ApplicationError> {
        let requested_actor_id = Self::build_supervised_actor_id(
            &identity.name,
            &identity.actor_type,
            namespace,
            node_id,
        )?;
        let canonical_actor_id = ActorId::from_canonical(&requested_actor_id).map_err(|e| {
            ApplicationError::Other(format!(
                "Invalid actor ID format '{}': {}",
                requested_actor_id, e
            ))
        })?;
        Ok((requested_actor_id, canonical_actor_id))
    }

    /// Registers the child's definition and logs it: the post-build phase of `build_wasm_actor`.
    /// The child's declared facets are NOT attached here: the supervisor attaches them on every
    /// start, so attaching them in the start function would attach them twice.
    /// `scope` is (namespace, tenant id).
    async fn announce_child_actor(
        actor: &plexspaces_actor::ActorInstance,
        service_locator: &Arc<dyn plexspaces_actor::ServiceLocator>,
        child_spec: &plexspaces_proto::supervision::v1::ChildSpec,
        identity: &plexspaces_proto::common::v1::ActorIdentity,
        scope: (&str, &str),
        module_hash: &str,
    ) {
        let actor_id = actor.id().to_string();

        register_child_definition(service_locator, actor, child_spec, scope.0, scope.1).await;
        log_child_initialized(&actor_id, identity, child_spec, module_hash);
    }

    /// Builds the (unstarted) actor around `behavior` in the request's scope and returns it with
    /// the node's actor registry.
    async fn build_registered_actor(
        service_locator: &Arc<dyn plexspaces_actor::ServiceLocator>,
        behavior: Box<dyn plexspaces_actor::actor_types::Actor>,
        canonical_actor_id: &ActorId,
        namespace: String,
        tenant_id: String,
        requested_actor_id: &str,
    ) -> Result<
        (
            plexspaces_actor::ActorInstance,
            Arc<plexspaces_actor::ActorRegistry>,
        ),
        ApplicationError,
    > {
        use plexspaces_actor::ActorBuilder;

        let registry = service_locator.actor_registry().await.ok_or_else(|| {
            ApplicationError::StartupFailed("ActorRegistry not found".to_string())
        })?;
        let local_node_id = registry.local_node_id();

        let spawn_spec = plexspaces_proto::actor::v1::ActorSpawnSpec {
            identity: Some(plexspaces_proto::common::v1::ActorIdentity {
                name: canonical_actor_id.name().to_string(),
                actor_type: canonical_actor_id.actor_type().to_string(),
            }),
            namespace,
            tenant_id,
            ..Default::default()
        };
        let actor = ActorBuilder::from_spec(behavior, &spawn_spec)
            .build(service_locator.clone(), local_node_id)
            .await
            .map_err(|e| {
                ApplicationError::ActorSpawnFailed(requested_actor_id.to_string(), e.to_string())
            })?;
        Ok((actor, registry))
    }

    /// Build a WASM actor with all services (unified helper)
    ///
    /// Single entry point for building WASM actors with full service wiring.
    /// Returns unstarted (Actor, ActorRef) that can be:
    /// - Started immediately (spawn_worker_actor_internal)
    /// - Managed by supervisor (factory function)
    ///
    /// ## Services Wired
    /// - ChannelService, TupleSpaceProvider, ObjectRegistry
    /// - JournalStorage, LockManager, KeyValueStore
    /// - All services from ServiceLocator
    async fn build_wasm_actor(
        node: Arc<dyn ApplicationNode>,
        child_spec: &plexspaces_proto::supervision::v1::ChildSpec,
        scope: ChildBuildScope,
    ) -> Result<(plexspaces_actor::ActorInstance, plexspaces_actor::ActorRef), ApplicationError>
    {
        let module_hash = scope.module_hash.clone();
        let module_hash = module_hash.as_str();
        let (tenant_id, namespace) = (scope.tenant_id.clone(), scope.namespace.clone());
        let identity = crate::child_spec_util::require_child_identity(child_spec)?;

        // Get ServiceLocator from node
        let service_locator = node.service_locator().ok_or_else(|| {
            ApplicationError::StartupFailed("ServiceLocator not available".to_string())
        })?;

        // Build ActorSpawnSpec from child_spec so create_wasm_instance_for_behavior has the
        // unified form.
        let build_spec = child_build_spec(child_spec, &namespace, &tenant_id);
        let (requested_actor_id, canonical_actor_id) =
            Self::requested_child_actor_id(identity, &namespace, node.id())?;

        // Derive init payload from spec + actor_id — same derivation used by reactivation path.
        let init_payload = plexspaces_actor::wasm_init_payload(&build_spec, &canonical_actor_id);

        // Create WASM instance using the caller-assigned actor ID so supervisor tracking,
        // shutdown, and routing stay aligned.
        let wasm_instance = Self::create_wasm_instance_for_behavior(
            node.clone(),
            &build_spec,
            scope,
            &requested_actor_id,
            &init_payload,
        )
        .await?;
        let behavior = wasm_actor_behavior(wasm_instance, &build_spec).await;

        // Identity and scope come from the API request, not from builder defaults.
        let namespace_for_registration = namespace.clone();
        let tenant_id_for_registration = tenant_id.clone();
        let (actor, registry) = Self::build_registered_actor(
            &service_locator,
            behavior,
            &canonical_actor_id,
            namespace,
            tenant_id,
            &requested_actor_id,
        )
        .await?;

        Self::announce_child_actor(
            &actor,
            &service_locator,
            child_spec,
            identity,
            (&namespace_for_registration, &tenant_id_for_registration),
            module_hash,
        )
        .await;

        // The durability facet (when declared) is attached by the actor factory. The guest's own
        // event log (`host-durability`) uses the same node journal storage but a separate log.

        let core_actor_ref = local_actor_ref(&actor, registry);

        Ok((actor, core_actor_ref))
    }

    /// Internal helper to spawn worker actor directly (without supervisor)
    ///
    /// Spawns a WASM actor immediately using the unified `build_wasm_actor` helper.
    /// Used when deploying without explicit supervisor management.
    async fn spawn_worker_actor_internal(
        node: Arc<dyn ApplicationNode>,
        child_spec: &plexspaces_proto::supervision::v1::ChildSpec,
        scope: ChildBuildScope,
    ) -> Result<String, ApplicationError> {
        let (mut actor, _actor_ref) =
            Self::build_wasm_actor(node.clone(), child_spec, scope).await?;

        let actor_id = actor.id().clone();

        // Get ServiceLocator for registration
        let service_locator = node.service_locator().ok_or_else(|| {
            ApplicationError::ActorSpawnFailed(
                actor_id.to_string(),
                "ServiceLocator not available".to_string(),
            )
        })?;

        // Start the actor
        let _handle = actor.start().await.map_err(|e| {
            ApplicationError::ActorSpawnFailed(actor_id.to_string(), format!("Start failed: {}", e))
        })?;

        // Register in ActorRegistry
        if let Some(registry) = service_locator.actor_registry().await {
            actor
                .register_started(
                    &registry,
                    plexspaces_proto::actor::v1::ActorVisibility::ActorVisibilityPublic,
                )
                .await
                .map_err(|e| {
                    ApplicationError::ActorSpawnFailed(actor_id.to_string(), e.to_string())
                })?;
        }

        Ok(actor_id.to_string())
    }

    /// A valid canonical actor id for the temporary supervisor-tree-loader instance.
    async fn temp_loader_actor_id(&self) -> Result<String, ApplicationError> {
        let namespace = self.namespace.read().await.clone();

        // Build a valid canonical actor ID for the temporary supervisor-tree-loader instance.
        let namespace = if namespace.is_empty() {
            "default".to_string()
        } else {
            namespace
        };
        let node_id = self
            .node
            .read()
            .await
            .as_ref()
            .map(|n| n.id().to_string())
            .unwrap_or_else(|| "local".to_string());
        let temp_actor_id =
            plexspaces_actor::ActorId::new("temp-loader", "wasm-loader", &namespace, &node_id)
                .map_err(|e| {
                    ApplicationError::StartupFailed(format!("Failed to build temp actor id: {}", e))
                })?
                .to_string();
        Ok(temp_actor_id)
    }

    /// Call get_supervisor_tree() function from WASM module
    ///
    /// Creates a temporary WASM instance and calls the exported `get_supervisor_tree()`
    /// function to retrieve the supervisor tree definition as protobuf.
    ///
    /// ## Function Signature
    /// `get_supervisor_tree() -> (ptr: i32, len: i32)`
    /// - Returns pointer and length to protobuf-encoded SupervisorSpec in WASM memory
    async fn call_get_supervisor_tree(
        &self,
        module: &plexspaces_wasm_runtime::WasmModule,
    ) -> Result<Option<SupervisorSpec>, ApplicationError> {
        use plexspaces_wasm_runtime::WasmConfig;

        // Create temporary instance to call the function
        // Use default config with reasonable limits
        let config = WasmConfig::default();

        let temp_actor_id = self.temp_loader_actor_id().await?;
        let temp_actor_id =
            plexspaces_actor::ActorId::from_canonical(&temp_actor_id).map_err(|e| {
                ApplicationError::StartupFailed(format!("invalid loader actor id: {e}"))
            })?;
        let instance = self
            .runtime
            .instantiate(
                module.clone(),
                temp_actor_id,
                &[], // No initial state needed
                config,
                None, // No channel service for temporary instance
                None, // No message sender for temporary instance
                None, // No tuplespace provider for temporary instance
                None, // No keyvalue store for temporary instance
                None, // No process group registry for temporary instance
                None, // No lock manager for temporary instance
                None, // No object registry for temporary instance
                None, // No journal storage for temporary instance
                None, // No blob service for temporary instance
                None, // No elastic pool for temporary instance
                None, // No outbound HTTP client for temporary instance
            )
            .await
            .map_err(|e| {
                let error_msg = format!(
                    "Failed to instantiate WASM module '{}' to load supervisor tree: {}. \
                    The module may be invalid or incompatible with the WASM runtime.",
                    module.name, e
                );
                tracing::error!(
                    application = %self.application_id,
                    module_name = %module.name,
                    error = %e,
                    "WASM module instantiation failed"
                );
                ApplicationError::StartupFailed(error_msg)
            })?;
        // Call get_supervisor_tree() function
        let spec_bytes = instance.get_supervisor_tree().await.map_err(|e| {
            ApplicationError::StartupFailed(format!("Failed to call get_supervisor_tree: {}", e))
        })?;

        decode_supervisor_spec(&spec_bytes)
    }

    /// The actor factory of the node, for stopping `actor_id`.
    async fn stop_actor_factory(
        node: &Arc<dyn ApplicationNode>,
        actor_id: &str,
    ) -> Result<Arc<dyn plexspaces_actor::ActorFactory>, ApplicationError> {
        let service_locator = node.service_locator().ok_or_else(|| {
            ApplicationError::ActorStopFailed(
                actor_id.to_string(),
                "ServiceLocator not available from node".to_string(),
            )
        })?;

        service_locator.get_actor_factory().await.ok_or_else(|| {
            ApplicationError::ActorStopFailed(
                actor_id.to_string(),
                "ActorFactory not available from ServiceLocator".to_string(),
            )
        })
    }

    /// Maps a failed actor stop: "not found" means it already stopped (fine), anything else is
    /// an error.
    fn stop_error_outcome(
        &self,
        e: &plexspaces_actor::ActorFactoryError,
        actor_id: &str,
    ) -> Result<(), ApplicationError> {
        // Not found: it might have already stopped.
        if crate::child_spec_util::is_actor_not_found(e) {
            if tracing::enabled!(tracing::Level::DEBUG) {
                tracing::debug!(
                    application = %self.application_id,
                    actor_id = %actor_id,
                    "Actor already stopped (not found)"
                );
            }
            Ok(()) // Actor already stopped, that's fine
        } else {
            tracing::warn!(
                application = %self.application_id,
                actor_id = %actor_id,
                error = %e,
                "Actor stop failed"
            );
            Err(ApplicationError::ActorStopFailed(
                actor_id.to_string(),
                e.to_string(),
            ))
        }
    }

    /// Maps one bounded actor stop (stopped, vanished or timed out go on) and logs it.
    fn resolve_stop_outcome(
        &self,
        outcome: Result<
            Result<(), plexspaces_actor::ActorFactoryError>,
            tokio::time::error::Elapsed,
        >,
        actor_id: &str,
        namespace: &str,
        progress: (usize, usize),
        budget: Duration,
    ) -> Result<(), ApplicationError> {
        let (progress_index, total_actors) = progress;
        match outcome {
            Ok(Ok(())) => {
                if tracing::enabled!(tracing::Level::INFO) {
                    let node_id = actor_id
                        .rsplit_once('@')
                        .map(|(_, node_id)| node_id)
                        .unwrap_or("");
                    tracing::info!(
                        application = %self.application_id,
                        actor_id = %actor_id,
                        node_id = %node_id,
                        namespace = %namespace,
                        progress = format!("{}/{}", progress_index, total_actors),
                        timeout_seconds = budget.as_secs(),
                        "Actor stopped successfully during application shutdown"
                    );
                }
                Ok(())
            }
            Ok(Err(e)) => self.stop_error_outcome(&e, actor_id),
            Err(_) => {
                // The shutdown goes on with the next actor, but this one may still run: the stop
                // is a failure, as for `SpecApplication`.
                tracing::warn!(
                    application = %self.application_id,
                    actor_id = %actor_id,
                    timeout_seconds = budget.as_secs(),
                    "Actor stop timeout reached, continuing shutdown"
                );
                Err(ApplicationError::ActorStopFailed(
                    actor_id.to_string(),
                    format!("not stopped within {} s", budget.as_secs()),
                ))
            }
        }
    }

    /// The node's service locator and the deploy-scope request context for undeploy cleanup.
    async fn undeploy_scope(
        &self,
    ) -> Result<
        (
            Arc<dyn plexspaces_actor::ServiceLocator>,
            plexspaces_actor::RequestContext,
            String,
        ),
        ApplicationError,
    > {
        // These three lookups come first because the owner key needs the scope and the registry
        // needs the node: without them nothing was deployed, so there is nothing to unregister.
        let node = {
            let node_opt = self.node.read().await;
            node_opt.clone().ok_or_else(|| {
                ApplicationError::StartupFailed("Node reference not set".to_string())
            })?
        };
        let service_locator = node.service_locator().ok_or_else(|| {
            ApplicationError::StartupFailed("ServiceLocator not available".to_string())
        })?;
        let (tenant_id, namespace) = self.deploy_scope().await?;
        // tenant-source: the application's deploy scope; cleanup of its own state, no caller.
        let ctx = plexspaces_actor::RequestContext::new_without_auth(tenant_id, namespace.clone());
        Ok((service_locator, ctx, namespace))
    }

    /// Stops the root supervisor by `deadline`, which force-stops what still runs in the tree;
    /// failures only log, the direct actor stop that follows covers what is left.
    async fn shutdown_root_supervisor(
        &self,
        root_supervisor: Option<Supervisor>,
        deadline: tokio::time::Instant,
    ) {
        // The supervisor tree stops by the deadline and force-stops what is still running
        // there; the fallback below only splits what is left among actors outside the tree.
        if let Some(root_supervisor) = root_supervisor {
            match root_supervisor.shutdown_by(deadline).await {
                Ok(()) => {
                    if tracing::enabled!(tracing::Level::TRACE) {
                        tracing::trace!(
                            application = %self.application_id,
                            "Root supervisor shutdown completed"
                        );
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        application = %self.application_id,
                        error = %e,
                        "Root supervisor shutdown failed, falling back to direct actor stop"
                    );
                }
            }
        }
    }

    /// Stops `actor_ids` newest first, each with an equal share of the time left before
    /// `deadline`; returns the failure texts and the number of actors stopped.
    async fn stop_actors_by_budget(
        &self,
        actor_ids: &[String],
        deadline: tokio::time::Instant,
    ) -> (Vec<String>, u32) {
        use tokio::time::Instant;

        // Stop actors in reverse order (children first, then parents); each gets an equal share
        // of what is left, so the whole fallback stays within `limit`.
        let mut errors = Vec::new();
        let mut stopped_count = 0u32;
        for (idx, actor_id) in actor_ids.iter().rev().enumerate() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let budget = per_actor_budget(remaining, actor_ids.len() - idx);
            if let Err(e) = self
                .stop_actor_gracefully(actor_id, idx + 1, actor_ids.len(), budget)
                .await
            {
                let error_msg = format!("Failed to stop actor '{}': {}", actor_id, e);
                tracing::warn!(
                    application = %self.application_id,
                    actor_id = %actor_id,
                    error = %e,
                    "Actor stop failed"
                );
                errors.push(error_msg);
            } else {
                stopped_count += 1;
            }
        }
        (errors, stopped_count)
    }

    /// Forgets the spawned actors (keeping them as the last stopped set) and the root
    /// supervisor; returns how many actors were spawned before clearing.
    async fn clear_after_stop(&self) -> u32 {
        // Get final actor count before clearing
        let final_actor_count = {
            let spawned = self.spawned_actor_ids.read().await;
            spawned.len() as u32
        };

        // Actor counts are automatically tracked by ActorRegistry

        // Clear spawned actor IDs
        {
            let mut spawned = self.spawned_actor_ids.write().await;
            let mut last_stopped = self.last_stopped_actor_ids.write().await;
            *last_stopped = spawned.clone();
            spawned.clear();
        }

        self.root_supervisor.clear();
        // A child task still holding the supervisor's event sender must not keep the old tree's
        // events flowing into the next start's subscribers.
        self.replace_fan_out(None);
        final_actor_count
    }

    /// Aborts the pending send_after timers of the shared timer pool.
    fn cancel_pending_timers(&self) {
        // Cancel all pending send_after timers before stopping actors.
        // Timers must be cancelled on undeploy (not on passivation) to prevent
        // "Actor not found" warnings after the application is fully torn down.
        if let Ok(mut handles) = self.shared_timer_pool.lock() {
            let count = handles.len();
            for handle in handles.drain(..) {
                handle.abort();
            }
            if count > 0 {
                tracing::debug!(
                    application = %self.application_id,
                    cancelled_timers = count,
                    "Cancelled pending send_after timers on undeploy"
                );
            }
        }
    }

    /// The live actors of the application's tenant and namespace in the node's registry.
    async fn live_namespace_actors(
        service_locator: &Arc<dyn plexspaces_actor::ServiceLocator>,
        ctx: &plexspaces_actor::RequestContext,
        namespace: &str,
    ) -> Vec<ActorId> {
        use plexspaces_actor::RequestContextExt;

        let Some(actor_registry) = service_locator.actor_registry().await else {
            return Vec::new();
        };
        actor_registry
            .live_actor_entries()
            .await
            .into_iter()
            .filter_map(|(entry_tenant_id, entry_namespace, actor_id)| {
                if entry_tenant_id == ctx.tenant_id() && entry_namespace == namespace {
                    Some(actor_id)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
    }

    /// Stops the live actors through the actor factory; a failure is recorded in
    /// `cleanup_errors` and does not stop the others. Returns the number stopped.
    async fn stop_live_actors(
        &self,
        service_locator: &Arc<dyn plexspaces_actor::ServiceLocator>,
        ctx: &plexspaces_actor::RequestContext,
        namespace: &str,
        live_actor_ids: &[ActorId],
        cleanup_errors: &mut Vec<String>,
    ) -> usize {
        use plexspaces_actor::ActorFactory;

        let mut stopped_live_actors = 0usize;
        if live_actor_ids.is_empty() {
            return stopped_live_actors;
        }
        match service_locator.get_actor_factory().await {
            None => {
                cleanup_errors.push("ActorFactory not available from ServiceLocator".to_string())
            }
            Some(actor_factory) => {
                let actor_factory: Arc<dyn ActorFactory> = actor_factory;
                for actor_id in live_actor_ids {
                    match actor_factory.stop_actor(ctx, actor_id).await {
                        Ok(()) => {
                            stopped_live_actors += 1;
                        }
                        Err(error) => {
                            tracing::warn!(
                                application = %self.application_id,
                                namespace = %namespace,
                                actor_id = %actor_id,
                                error = %error,
                                "Failed to stop live actor during undeploy cleanup"
                            );
                            cleanup_errors.push(format!("stop actor {actor_id}: {error}"));
                        }
                    }
                }
            }
        }
        stopped_live_actors
    }

    /// Purges the namespace's journal records, object-registry entries and shard groups at once;
    /// each failure or overrun is recorded in `cleanup_errors` and the other steps still run.
    /// Returns (records, registrations, shard groups).
    async fn purge_scoped_state(
        service_locator: &Arc<dyn plexspaces_actor::ServiceLocator>,
        ctx: &plexspaces_actor::RequestContext,
        namespace: &str,
        cleanup_errors: &mut Vec<String>,
    ) -> (u64, u64, usize) {
        // The namespace is the application name and the manager refuses a second application of
        // that name, so one scoped purge removes only this application's state.
        let journal = async {
            match service_locator.get_scoped_purge().await {
                Some(storage) => {
                    bounded_purge("purge journal namespace", storage.purge_namespace(ctx)).await
                }
                None => Ok(0),
            }
        };
        let registry = async {
            match service_locator.get_object_registry().await {
                Some(registry) => {
                    bounded_purge(
                        "unregister object registry entries",
                        registry.unregister_all(ctx),
                    )
                    .await
                }
                None => Ok(0),
            }
        };
        // Shard groups of (tenant, namespace) go too, so a re-deployment starts clean.
        let groups = async {
            match service_locator.get_actor_service().await {
                Some(service) => {
                    bounded_purge(
                        "purge shard groups",
                        service.purge_shard_groups_for_namespace(ctx, namespace),
                    )
                    .await
                }
                None => Ok(0),
            }
        };
        let (journal, registry, groups) = tokio::join!(journal, registry, groups);
        let mut counts = (0, 0, 0);
        match journal {
            Ok(purged) => counts.0 = purged,
            Err(e) => cleanup_errors.push(e),
        }
        match registry {
            Ok(removed) => counts.1 = removed,
            Err(e) => cleanup_errors.push(e),
        }
        match groups {
            Ok(purged) => counts.2 = purged,
            Err(e) => cleanup_errors.push(e),
        }
        counts
    }

    /// Stops an actor through the actor factory within `budget`.
    ///
    /// ## Timeout Handling
    /// - If `budget` is reached, the stop fails (the actor may still run); the caller goes on
    ///   with the next actor
    /// - If actor not found, treats as success (already stopped)
    async fn stop_actor_gracefully(
        &self,
        actor_id: &str,
        progress_index: usize,
        total_actors: usize,
        budget: Duration,
    ) -> Result<(), ApplicationError> {
        use plexspaces_actor::{RequestContext, RequestContextExt};
        use tokio::time::timeout;

        // Get node reference
        let node_ref = {
            let node_opt = self.node.read().await;
            node_opt.clone()
        };

        if let Some(node) = node_ref {
            let actor_factory = Self::stop_actor_factory(&node, actor_id).await?;

            let tenant_id = self.tenant_id.read().await.clone();
            let namespace = self.namespace.read().await.clone();
            // tenant-source: the application's own tenant and namespace; the application owns its
            // actors and stops them itself, no caller is involved.
            let ctx = RequestContext::new_without_auth(tenant_id, namespace.clone());

            let actor_id_string = actor_id.to_string();
            let actor_id_typed = ActorId::from_canonical(&actor_id_string).map_err(|e| {
                ApplicationError::ActorStopFailed(
                    actor_id_string.clone(),
                    format!("Invalid canonical actor ID for shutdown: {}", e),
                )
            })?;
            let outcome = timeout(budget, actor_factory.stop_actor(&ctx, &actor_id_typed)).await;
            let progress = (progress_index, total_actors);
            self.resolve_stop_outcome(outcome, actor_id, &namespace, progress, budget)
        } else {
            Err(ApplicationError::ShutdownFailed(
                "Node reference not available for shutdown".to_string(),
            ))
        }
    }
}

/// The time each of `running` actors may take to stop when `remaining` is left: an equal share,
/// so the direct-stop fallback never exceeds the caller's limit. No actors share nothing.
fn per_actor_budget(remaining: Duration, running: usize) -> Duration {
    let shares = u32::try_from(running).unwrap_or(u32::MAX);
    remaining.checked_div(shares).unwrap_or(Duration::ZERO)
}

#[async_trait]
impl Application for WasmApplication {
    fn name(&self) -> &str {
        &self.application_id
    }

    fn supervisor_spec(&self) -> Option<&plexspaces_proto::supervision::v1::SupervisorSpec> {
        self.spec().and_then(|spec| spec.supervisor.as_ref())
    }

    fn settings(&self) -> crate::ApplicationSettings<'_> {
        self.spec()
            .map(crate::ApplicationSettings::from_spec)
            .unwrap_or_default()
    }

    fn version(&self) -> &str {
        &self.version
    }

    async fn start(&mut self, node: Arc<dyn ApplicationNode>) -> Result<(), ApplicationError> {
        let mut is_running = self.is_running.write().await;
        if *is_running {
            return Err(ApplicationError::InvalidState {
                application: self.application_id.clone(),
                state: ApplicationState::ApplicationStateRunning,
                expected: ApplicationState::ApplicationStateCreated,
            });
        }

        // Log environment variables if available
        if let Some(spec) = &self.spec {
            if !spec.env.is_empty() && tracing::enabled!(tracing::Level::DEBUG) {
                tracing::debug!(
                    application = %self.application_id,
                    env_var_count = spec.env.len(),
                    env_vars = ?spec.env.keys().collect::<Vec<_>>(),
                    "WASM application environment variables available"
                );
            }
        }

        // Store node reference for shutdown
        {
            let mut node_ref = self.node.write().await;
            *node_ref = Some(node.clone());
        }

        // Register behaviors from supervisor tree (for ShardGroup support)
        // This allows ShardGroups to spawn actors using the registered behavior class
        // (`actor_identity.actor_type`).
        // A refused registration (class owned by another application in this scope) fails the
        // start: running with another application's behavior under this name is never right.
        self.register_behaviors_from_supervisor_tree(node.clone())
            .await?;

        // Try to load supervisor tree OR spawn simple actor
        // Supervisors are OPTIONAL - simple WASM actors can run without them
        let actor_ids = match self
            .load_supervisor_tree_or_simple_actor(node.clone())
            .await
        {
            Ok(ids) => ids,
            Err(e) => {
                tracing::error!(
                    application = %self.application_id,
                    error = %e,
                    "Failed to start application"
                );
                return Err(e);
            }
        };

        // Actor counts are automatically tracked by ActorRegistry when actors are spawned
        let actor_count = actor_ids.len();

        // Mark as running
        *is_running = true;

        tracing::trace!(
            application = %self.application_id,
            actor_count = actor_count,
            "WASM application started successfully"
        );

        Ok(())
    }

    async fn stop(&mut self, limit: Duration) -> Result<(), ApplicationError> {
        use tokio::time::Instant;

        // The limit counts from this call, so the wait for the `is_running` lock is part of it.
        let started = Instant::now();
        let deadline = started + plexspaces_common::release_config::bounded_shutdown_limit(limit);
        let mut is_running = self.is_running.write().await;
        // A start that failed part-way leaves actors and a supervisor behind; stop cleans them.
        let left_by_failed_start =
            !self.spawned_actor_ids.read().await.is_empty() || self.root_supervisor.is_installed();
        if !*is_running && !left_by_failed_start {
            return Err(ApplicationError::InvalidState {
                application: self.application_id.clone(),
                state: ApplicationState::ApplicationStateStopped,
                expected: ApplicationState::ApplicationStateRunning,
            });
        }

        // Stop all actors in supervisor tree (in reverse order) with overall timeout
        let actor_ids = {
            let spawned = self.spawned_actor_ids.read().await;
            spawned.clone()
        };

        let root_supervisor = self.root_supervisor.get();

        tracing::info!(
            application = %self.application_id,
            actor_count = actor_ids.len(),
            timeout_seconds = limit.as_secs(),
            "Starting graceful shutdown with timeout"
        );

        self.shutdown_root_supervisor(root_supervisor, deadline)
            .await;

        let (errors, stopped_count) = self.stop_actors_by_budget(&actor_ids, deadline).await;

        let final_actor_count = self.clear_after_stop().await;

        // Mark as stopped (even if errors occurred)
        *is_running = false;

        tracing::info!(
            application = %self.application_id,
            stopped_count = stopped_count,
            total_count = actor_ids.len(),
            error_count = errors.len(),
            actor_count = final_actor_count,
            "WASM application stopped"
        );

        // If any errors occurred, return error
        if !errors.is_empty() {
            return Err(ApplicationError::ShutdownFailed(format!(
                "Errors during shutdown: {}",
                errors.join(", ")
            )));
        }

        Ok(())
    }

    async fn tree_failure(&self) -> Option<tokio::sync::watch::Receiver<bool>> {
        self.root_supervisor.failure()
    }

    async fn health_check(&self) -> HealthStatus {
        let is_running = self.is_running.read().await;
        if *is_running && !self.root_supervisor.has_failed() {
            HealthStatus::HealthStatusHealthy
        } else {
            HealthStatus::HealthStatusUnhealthy
        }
    }

    async fn bind_registration(&self, tenant_id: &str, name: &str) -> Result<(), ApplicationError> {
        self.set_tenant_namespace(tenant_id.to_string(), name.to_string())
            .await
    }

    fn declared_spec(&self) -> Option<&ApplicationSpec> {
        self.spec()
    }

    fn module_hash_for_cleanup(&self) -> Option<String> {
        Some(self.module_hash().to_string())
    }

    async fn cleanup_for_undeploy(&mut self) -> Result<(), ApplicationError> {
        self.cancel_pending_timers();

        let (service_locator, ctx, namespace) = self.undeploy_scope().await?;
        // Every cleanup step runs even when an earlier one fails, so a failed journal purge
        // does not leave registrations or shard groups of a dead application behind. The
        // failures are reported together at the end.
        let mut cleanup_errors: Vec<String> = Vec::new();

        // Its behavior classes go with the application, so a later application may take the
        // key and no restart can rebuild the removed module.
        if let Some(behavior_registry) = service_locator.get_behavior_registry().await {
            behavior_registry
                .unregister_owner(&ctx, &self.application_id)
                .await;
        }

        let mut actor_ids = {
            let last_stopped = self.last_stopped_actor_ids.read().await;
            last_stopped.clone()
        };

        let live_actor_ids = Self::live_namespace_actors(&service_locator, &ctx, &namespace).await;
        let stopped_live_actors = self
            .stop_live_actors(
                &service_locator,
                &ctx,
                &namespace,
                &live_actor_ids,
                &mut cleanup_errors,
            )
            .await;
        actor_ids.extend(
            live_actor_ids
                .into_iter()
                .map(|actor_id| actor_id.to_string()),
        );

        let virtual_cleanup = if let Some(manager) = service_locator.virtual_actor_manager().await {
            manager
                .unregister_namespace(ctx.tenant_id(), &namespace)
                .await
        } else {
            plexspaces_actor::virtual_actor_manager::VirtualActorNamespaceCleanup::default()
        };
        actor_ids.extend(
            virtual_cleanup
                .actor_ids
                .iter()
                .map(|actor_id| actor_id.to_string()),
        );
        actor_ids.sort();
        actor_ids.dedup();

        let (purged_records, removed_registrations, purged_shard_groups) =
            Self::purge_scoped_state(&service_locator, &ctx, &namespace, &mut cleanup_errors).await;

        tracing::info!(
            application = %self.application_id,
            namespace = %namespace,
            actor_count = actor_ids.len(),
            stopped_live_actors = stopped_live_actors,
            removed_virtual_types = virtual_cleanup.actor_types.len(),
            purged_records = purged_records,
            removed_registrations = removed_registrations,
            purged_shard_groups = purged_shard_groups,
            failed_steps = cleanup_errors.len(),
            "Application undeploy cleanup completed"
        );

        if cleanup_errors.is_empty() {
            Ok(())
        } else {
            Err(ApplicationError::ShutdownFailed(format!(
                "undeploy cleanup of application '{}' had {} failed step(s): {}",
                self.application_id,
                cleanup_errors.len(),
                cleanup_errors.join("; ")
            )))
        }
    }
}

/// Longest one undeploy purge step may take; a store that never answers must not hold the
/// undeploy, and the other steps run meanwhile.
const PURGE_STEP_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Runs one purge step within [`PURGE_STEP_LIMIT`], as the text a failure or overrun is recorded
/// under.
async fn bounded_purge<T, E: std::fmt::Display>(
    step: &str,
    purge: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, String> {
    match tokio::time::timeout(PURGE_STEP_LIMIT, purge).await {
        Ok(Ok(done)) => Ok(done),
        Ok(Err(e)) => Err(format!("{step}: {e}")),
        Err(_) => Err(format!(
            "{step}: not finished in {}s",
            PURGE_STEP_LIMIT.as_secs()
        )),
    }
}

#[cfg(test)]
mod tests {

    #[tokio::test(start_paused = true)]
    async fn a_purge_step_that_never_answers_is_cut_at_the_limit() {
        let started = tokio::time::Instant::now();

        let outcome = bounded_purge::<u64, String>("purge x", std::future::pending()).await;

        assert_eq!(outcome, Err("purge x: not finished in 60s".to_string()));
        assert_eq!(started.elapsed(), PURGE_STEP_LIMIT);
    }

    #[tokio::test(start_paused = true)]
    async fn a_purge_step_reports_its_count_or_its_failure() {
        assert_eq!(
            bounded_purge::<u64, String>("s", async { Ok(3) }).await,
            Ok(3)
        );
        assert_eq!(
            bounded_purge::<u64, String>("s", async { Err("boom".to_string()) }).await,
            Err("s: boom".to_string())
        );
    }
    use super::*;
    use crate::ApplicationNode;
    use plexspaces_wasm_runtime::WasmRuntime;
    use std::sync::Arc;

    #[test]
    fn only_the_reserved_reminder_is_an_alarm() {
        let fired = |message_type: &str, reminder: &str| Message {
            message_type: message_type.to_string(),
            headers: std::collections::HashMap::from([(
                "reminder_name".to_string(),
                reminder.to_string(),
            )]),
            ..Default::default()
        };
        assert!(is_alarm_fired(&fired("ReminderFired", "__alarm__")));
        assert!(!is_alarm_fired(&fired("ReminderFired", "billing")));
        assert!(!is_alarm_fired(&fired("cast", "__alarm__")));
        assert!(!is_alarm_fired(&Message::default()));
    }

    #[test]
    fn test_try_msg_type_from_payload_message_type_canonical() {
        assert_eq!(
            try_msg_type_from_payload(br#"{"message_type":"workflow_run","order_id":"o1"}"#),
            Some("workflow_run".to_string())
        );
        assert_eq!(
            try_msg_type_from_payload(br#"{"message_type":"workflow_signal:cancel"}"#),
            Some("workflow_signal:cancel".to_string())
        );
        assert_eq!(
            try_msg_type_from_payload(br#"{"message_type":"workflow_query:status"}"#),
            Some("workflow_query:status".to_string())
        );
    }

    #[test]
    fn test_try_msg_type_from_payload_op_alias() {
        assert_eq!(
            try_msg_type_from_payload(br#"{"op":"workflow_run","order_id":"o1"}"#),
            Some("workflow_run".to_string())
        );
        assert_eq!(try_msg_type_from_payload(br#"{"op":"call"}"#), None);
        assert_eq!(try_msg_type_from_payload(br#"{"op":"cast"}"#), None);
    }

    #[test]
    fn test_try_msg_type_from_payload_msg_type_alias() {
        assert_eq!(
            try_msg_type_from_payload(br#"{"msg_type":"get_status"}"#),
            Some("get_status".to_string())
        );
    }

    #[test]
    fn test_try_msg_type_from_payload_message_type_takes_precedence() {
        let payload = br#"{"op":"other","message_type":"workflow_run"}"#;
        assert_eq!(
            try_msg_type_from_payload(payload),
            Some("workflow_run".to_string())
        );
    }

    // Mock ApplicationNode for testing
    struct MockApplicationNode;

    #[async_trait]
    impl ApplicationNode for MockApplicationNode {
        fn id(&self) -> &str {
            "test-node"
        }

        fn listen_addr(&self) -> &str {
            "127.0.0.1:8000"
        }
    }

    async fn create_test_runtime() -> Arc<WasmRuntime> {
        Arc::new(
            WasmRuntime::new()
                .await
                .expect("Failed to create WASM runtime"),
        )
    }

    #[tokio::test]
    async fn test_wasm_application_new() {
        let runtime = create_test_runtime().await;
        let app = WasmApplication::new(
            "test-app".to_string(),
            "1.0.0".to_string(),
            "abc123".to_string(),
            runtime,
            None,
        );

        assert_eq!(app.name(), "test-app");
        assert_eq!(app.version(), "1.0.0");
        assert_eq!(app.module_hash(), "abc123");
        assert!(app.spec().is_none());
    }

    #[test]
    fn test_build_supervised_actor_id_includes_type_namespace_and_node() {
        // name == type (same child_id for both)
        let actor_id = WasmApplication::build_supervised_actor_id(
            "leader",
            "leader",
            "heat-diffusion-rust",
            "test-1",
        )
        .unwrap();
        let parsed = ActorId::from_canonical(&actor_id).expect("actor id should parse");

        // Supervised actors have stable deterministic IDs using child_id as name.
        assert_eq!(parsed.name(), "leader");
        assert_eq!(parsed.actor_type(), "leader");
        assert_eq!(parsed.namespace(), "heat-diffusion-rust");
        assert_eq!(parsed.node_id(), "test-1");

        // actor_type distinct from child_id (e.g. inference_worker_a uses type inference_worker)
        let actor_id2 = WasmApplication::build_supervised_actor_id(
            "inference_worker_a",
            "inference_worker",
            "my-app",
            "node-1",
        )
        .unwrap();
        let parsed2 = ActorId::from_canonical(&actor_id2).expect("actor id should parse");
        assert_eq!(parsed2.name(), "inference_worker_a");
        assert_eq!(parsed2.actor_type(), "inference_worker");
        assert_eq!(parsed2.namespace(), "my-app");
    }

    #[test]
    fn an_empty_namespace_is_a_config_error_not_a_panic() {
        let err =
            WasmApplication::build_supervised_actor_id("leader", "leader", "", "n1").unwrap_err();
        assert!(matches!(err, ApplicationError::ConfigError(_)), "{err:?}");
    }

    #[tokio::test]
    async fn test_wasm_application_with_spec() {
        let runtime = create_test_runtime().await;
        let spec = ApplicationSpec {
            name: "test-app".to_string(),
            version: "1.0.0".to_string(),
            description: "Test application".to_string(),
            r#type: plexspaces_proto::application::v1::ApplicationType::ApplicationTypeActive
                .into(),
            dependencies: vec![],
            env: std::collections::HashMap::new(),
            supervisor: None,
            ..Default::default()
        };

        let app = WasmApplication::new(
            "test-app".to_string(),
            "1.0.0".to_string(),
            "abc123".to_string(),
            runtime,
            Some(spec.clone()),
        );

        assert_eq!(app.name(), "test-app");
        assert_eq!(app.version(), "1.0.0");
        assert!(app.spec().is_some());
        assert_eq!(app.spec().unwrap().name, "test-app");
    }

    #[tokio::test]
    async fn the_dependencies_of_the_spec_are_the_dependencies_of_the_application() {
        let runtime = create_test_runtime().await;
        let app = |spec: Option<ApplicationSpec>| {
            WasmApplication::new(
                "app".to_string(),
                "1.0.0".to_string(),
                "hash".to_string(),
                runtime.clone(),
                spec,
            )
        };
        let with_dependencies = ApplicationSpec {
            name: "app".to_string(),
            dependencies: vec!["db".to_string(), "cache".to_string()],
            ..Default::default()
        };

        assert_eq!(
            app(Some(with_dependencies)).settings().dependencies,
            ["db", "cache"]
        );
        assert!(
            app(None).settings().dependencies.is_empty(),
            "an application without a spec depends on nothing"
        );
        assert!(app(None).settings().start_timeout.is_none());
    }

    #[tokio::test]
    async fn guests_may_only_use_the_service_links_the_spec_declares() {
        use plexspaces_proto::application::v1::ApplicationServiceLinkRequirement;
        let runtime = create_test_runtime().await;
        let app = |spec: Option<ApplicationSpec>| {
            WasmApplication::new(
                "app".to_string(),
                "1.0.0".to_string(),
                "hash".to_string(),
                runtime.clone(),
                spec,
            )
        };
        let declaring = ApplicationSpec {
            required_service_links: vec![
                ApplicationServiceLinkRequirement {
                    link_name: "weather-api".to_string(),
                    policy_template: None,
                },
                ApplicationServiceLinkRequirement {
                    link_name: "payments-api".to_string(),
                    policy_template: Some("strict".to_string()),
                },
            ],
            ..Default::default()
        };

        assert_eq!(
            app(Some(declaring)).allowed_service_links(),
            ["weather-api".to_string(), "payments-api".to_string()]
                .into_iter()
                .collect()
        );
        assert!(app(Some(ApplicationSpec::default()))
            .allowed_service_links()
            .is_empty());
        assert!(app(None).allowed_service_links().is_empty());
    }

    #[tokio::test]
    async fn the_grant_carries_the_declared_links_and_extra_namespaces() {
        use plexspaces_proto::application::v1::ApplicationServiceLinkRequirement;
        let runtime = create_test_runtime().await;
        let app = |spec: Option<ApplicationSpec>| {
            WasmApplication::new(
                "test-app".to_string(),
                "1.0.0".to_string(),
                "hash".to_string(),
                runtime.clone(),
                spec,
            )
        };
        let declaring = ApplicationSpec {
            required_service_links: vec![ApplicationServiceLinkRequirement {
                link_name: "weather-api".to_string(),
                policy_template: None,
            }],
            allowed_namespaces: vec!["shared".to_string(), "audit".to_string()],
            ..Default::default()
        };

        let grant = app(Some(declaring)).grant();
        assert_eq!(
            grant.allowed_service_links,
            ["weather-api".to_string()].into()
        );
        assert_eq!(
            grant.allowed_namespaces,
            ["shared".to_string(), "audit".to_string()]
        );
        // No spec, or a spec that declares nothing, grants nothing.
        assert_eq!(app(None).grant(), AppGrant::default());
        assert_eq!(
            app(Some(ApplicationSpec::default())).grant(),
            AppGrant::default()
        );
        assert!(app(None).allowed_namespaces().is_empty());
    }

    #[tokio::test]
    async fn an_application_needs_a_tenant_to_deploy_under() {
        let runtime = create_test_runtime().await;
        let app = WasmApplication::new(
            "test-app".to_string(),
            "1.0.0".to_string(),
            "hash".to_string(),
            runtime,
            None,
        );

        let error = app.deploy_scope().await.unwrap_err();
        assert!(
            matches!(error, ApplicationError::ConfigError(_)),
            "{error:?}"
        );
        let error = app
            .set_tenant_namespace(String::new(), "test-app".to_string())
            .await
            .unwrap_err();
        assert!(
            matches!(error, ApplicationError::ConfigError(_)),
            "{error:?}"
        );
        let unrecorded = app.deploy_scope().await.unwrap_err();
        assert!(
            matches!(unrecorded, ApplicationError::ConfigError(_)),
            "a rejected tenant is not recorded: {unrecorded:?}"
        );

        app.set_tenant_namespace("tenant-a".to_string(), "test-app".to_string())
            .await
            .unwrap();
        assert_eq!(
            app.deploy_scope().await.unwrap(),
            ("tenant-a".to_string(), "test-app".to_string())
        );
    }

    #[tokio::test]
    async fn registration_still_gives_a_wasm_application_the_callers_tenant() {
        // The WASM branch of `register` is untouched by the native tenant binding
        use plexspaces_actor::ApplicationManager as _;
        let runtime = create_test_runtime().await;
        let app = WasmApplication::new(
            "wasm-app".to_string(),
            "1.0.0".to_string(),
            "hash".to_string(),
            runtime,
            None,
        );
        let manager = crate::application_manager::ApplicationManagerImpl::new();
        let ctx = plexspaces_common::RequestContext::new_without_auth(
            "tenant-w".to_string(),
            "wasm-app".to_string(),
        );

        manager.register(&ctx, Box::new(app)).await.unwrap();

        assert_eq!(
            manager.get_state(&ctx, "wasm-app").await,
            Some(plexspaces_proto::v1::application::ApplicationState::ApplicationStateCreated)
        );
    }

    #[tokio::test]
    async fn a_node_without_a_service_locator_fails_the_start_of_a_simple_application() {
        let mut app = WasmApplication::new(
            "no-locator".to_string(),
            "1.0.0".to_string(),
            "abc123".to_string(),
            create_test_runtime().await,
            None,
        );

        let started = app.start(Arc::new(MockApplicationNode)).await;

        assert!(
            matches!(
                started,
                Err(ApplicationError::StartupFailed(ref m)) if m.contains("ServiceLocator")
            ),
            "{started:?}"
        );
    }

    #[tokio::test]
    async fn test_wasm_application_start_success() {
        let locator = fixture_locator().await;
        let mut app = fixture_app("wasm-application-start-success", None).await;

        let node: Arc<dyn ApplicationNode> = Arc::new(LocatorNode(locator.clone()));
        let result = app.start(node).await;
        assert!(result.is_ok(), "Start should succeed: {:?}", result);

        // Verify health check returns healthy
        let health = app.health_check().await;
        assert_eq!(health, HealthStatus::HealthStatusHealthy);
    }

    #[tokio::test]
    async fn test_wasm_application_start_twice_fails() {
        let locator = fixture_locator().await;
        let mut app = fixture_app("wasm-application-start-twice-fails", None).await;

        let node: Arc<dyn ApplicationNode> = Arc::new(LocatorNode(locator.clone()));

        // First start should succeed
        let result1 = app.start(node.clone()).await;
        assert!(result1.is_ok(), "First start should succeed: {:?}", result1);

        // Second start should fail
        let result2 = app.start(node).await;
        assert!(
            matches!(
                result2,
                Err(ApplicationError::InvalidState {
                    state: ApplicationState::ApplicationStateRunning,
                    ..
                })
            ),
            "a second start is an invalid-state error: {result2:?}"
        );
    }

    #[tokio::test]
    async fn test_wasm_application_stop_success() {
        let locator = fixture_locator().await;
        let mut app = fixture_app("wasm-application-stop-success", None).await;

        let node: Arc<dyn ApplicationNode> = Arc::new(LocatorNode(locator.clone()));

        // Start first
        app.start(node).await.expect("Start should succeed");

        // Stop should succeed
        let result = app.stop(STOP_LIMIT).await;
        assert!(result.is_ok(), "Stop should succeed: {:?}", result);

        // Verify health check returns unhealthy
        let health = app.health_check().await;
        assert_eq!(health, HealthStatus::HealthStatusUnhealthy);
    }

    #[tokio::test]
    async fn test_wasm_application_stop_before_start_fails() {
        let runtime = create_test_runtime().await;
        let mut app = WasmApplication::new(
            "test-app".to_string(),
            "1.0.0".to_string(),
            "abc123".to_string(),
            runtime,
            None,
        );

        // Stop without starting should fail
        let result = app.stop(STOP_LIMIT).await;
        match result {
            Err(ApplicationError::InvalidState {
                state, expected, ..
            }) => {
                assert_eq!(state, ApplicationState::ApplicationStateStopped);
                assert_eq!(expected, ApplicationState::ApplicationStateRunning);
            }
            _ => panic!("Expected ApplicationError::InvalidState, got: {:?}", result),
        }
    }

    #[tokio::test]
    async fn test_wasm_application_health_check_when_stopped() {
        let runtime = create_test_runtime().await;
        let app = WasmApplication::new(
            "test-app".to_string(),
            "1.0.0".to_string(),
            "abc123".to_string(),
            runtime,
            None,
        );

        // Health check when stopped should return unhealthy
        let health = app.health_check().await;
        assert_eq!(health, HealthStatus::HealthStatusUnhealthy);
    }

    #[tokio::test]
    async fn test_wasm_application_health_check_when_running() {
        let locator = fixture_locator().await;
        let mut app = fixture_app("wasm-application-health-check-when-running", None).await;

        let node: Arc<dyn ApplicationNode> = Arc::new(LocatorNode(locator.clone()));
        app.start(node).await.expect("Start should succeed");

        // Health check when running should return healthy
        let health = app.health_check().await;
        assert_eq!(health, HealthStatus::HealthStatusHealthy);
    }

    #[tokio::test]
    async fn test_wasm_application_lifecycle() {
        let locator = fixture_locator().await;
        let mut app = fixture_app("wasm-application-lifecycle", None).await;

        let node: Arc<dyn ApplicationNode> = Arc::new(LocatorNode(locator.clone()));

        // Initial state: stopped
        assert_eq!(
            app.health_check().await,
            HealthStatus::HealthStatusUnhealthy
        );

        // Start
        app.start(node.clone()).await.expect("Start should succeed");
        assert_eq!(app.health_check().await, HealthStatus::HealthStatusHealthy);

        // Stop
        app.stop(STOP_LIMIT).await.expect("Stop should succeed");
        assert_eq!(
            app.health_check().await,
            HealthStatus::HealthStatusUnhealthy
        );

        // Can start again after stop
        app.start(node)
            .await
            .expect("Start after stop should succeed");
        assert_eq!(app.health_check().await, HealthStatus::HealthStatusHealthy);
    }

    #[tokio::test]
    async fn test_wasm_application_concurrent_health_checks() {
        let locator = fixture_locator().await;
        let mut app = fixture_app("wasm-application-concurrent-health-checks", None).await;

        let node: Arc<dyn ApplicationNode> = Arc::new(LocatorNode(locator.clone()));
        app.start(node).await.expect("Start should succeed");

        // Concurrent health checks should all return healthy
        // Use Arc to share the application across tasks
        let app_arc = Arc::new(app);
        let handles: Vec<_> = (0..10)
            .map(|_| {
                let app_clone = app_arc.clone();
                tokio::spawn(async move { app_clone.health_check().await })
            })
            .collect();

        for handle in handles {
            let health = handle.await.expect("Health check should complete");
            assert_eq!(health, HealthStatus::HealthStatusHealthy);
        }
    }

    // TDD Tests for load_supervisor_tree()

    #[tokio::test]
    async fn test_load_supervisor_tree_from_spec() {
        // One actor per child of spec.supervisor, under its deterministic canonical id.
        let locator = fixture_locator().await;
        let node: Arc<dyn ApplicationNode> = Arc::new(LocatorNode(locator));
        let app = fixture_app("fixture-tree", None).await;

        let mut actor_ids = app
            .load_supervisor_tree(node)
            .await
            .expect("the tree loads");

        actor_ids.sort();
        let expected = |name: &str, class: &str| {
            ActorId::new(name, class, "fixture-tree", "test-node")
                .unwrap()
                .to_string()
        };
        let mut want = vec![expected("ping", "PingActor"), expected("echo", "EchoActor")];
        want.sort();
        assert_eq!(actor_ids, want);
    }

    #[tokio::test]
    async fn a_node_without_a_service_locator_cannot_load_the_tree() {
        let app = fixture_app("fixture-no-locator", None).await;

        let refused = app
            .load_supervisor_tree(Arc::new(MockApplicationNode))
            .await;

        assert!(
            matches!(&refused, Err(ApplicationError::StartupFailed(reason))
                if reason == "ServiceLocator not available from node"),
            "got {refused:?}"
        );
    }

    #[tokio::test]
    async fn test_load_supervisor_tree_from_wasm_function() {
        // Test loading supervisor tree from WASM function export
        // This test documents the expected behavior for WASM-based supervisor trees

        // First, we need to deploy a WASM module with get_supervisor_tree() function
        // For now, test that it handles missing module gracefully
        let runtime = create_test_runtime().await;
        let app = WasmApplication::new(
            "test-app".to_string(),
            "1.0.0".to_string(),
            "nonexistent-hash".to_string(), // Module doesn't exist
            runtime,
            None, // No spec, should try WASM function
        );

        let node: Arc<dyn ApplicationNode> = Arc::new(MockApplicationNode);

        let result = app.load_supervisor_tree(node).await;
        assert!(
            matches!(result, Err(ApplicationError::StartupFailed(_))),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn test_load_supervisor_tree_error_module_not_found() {
        // Test error handling when WASM module is not found
        let runtime = create_test_runtime().await;
        let app = WasmApplication::new(
            "test-app".to_string(),
            "1.0.0".to_string(),
            "nonexistent-hash".to_string(), // Module doesn't exist
            runtime,
            None,
        );

        let node: Arc<dyn ApplicationNode> = Arc::new(MockApplicationNode);
        let result = app.load_supervisor_tree(node).await;

        assert!(
            matches!(
                result,
                Err(ApplicationError::StartupFailed(ref m)) if m.contains("nonexistent-hash")
            ),
            "an unknown module is a typed start failure: {result:?}"
        );
    }

    #[test]
    fn the_remaining_time_is_split_evenly_over_the_running_actors() {
        assert_eq!(
            per_actor_budget(Duration::from_secs(30), 3),
            Duration::from_secs(10)
        );
        assert_eq!(
            per_actor_budget(Duration::from_secs(1), 4),
            Duration::from_millis(250)
        );
    }

    #[test]
    fn one_running_actor_gets_all_the_remaining_time() {
        assert_eq!(
            per_actor_budget(Duration::from_secs(7), 1),
            Duration::from_secs(7)
        );
    }

    #[test]
    fn no_running_actor_shares_nothing_and_divides_by_nothing() {
        assert_eq!(per_actor_budget(Duration::from_secs(7), 0), Duration::ZERO);
    }

    #[test]
    fn no_remaining_time_leaves_every_actor_a_zero_budget() {
        assert_eq!(per_actor_budget(Duration::ZERO, 5), Duration::ZERO);
    }

    // TDD Tests for stop()

    #[tokio::test]
    async fn test_stop_gracefully_shuts_down_actors() {
        // Test that stop() gracefully shuts down all actors in supervisor tree
        let locator = fixture_locator().await;
        let mut app = fixture_app("stop-gracefully-shuts-down-actors", None).await;

        let tracking_node = Arc::new(LocatorNode(locator.clone()));

        // Start application (spawns actors)
        app.start(tracking_node.clone())
            .await
            .expect("Start should succeed");

        // Stop application (should stop all actors)
        app.stop(STOP_LIMIT).await.expect("Stop should succeed");
    }

    /// Limit the tests that do not measure time pass to `stop`.
    const STOP_LIMIT: Duration = Duration::from_secs(30);

    /// An actor factory whose stops never finish; it records when each stop began.
    #[derive(Default)]
    struct HangingStopFactory {
        stops: std::sync::Mutex<Vec<(String, tokio::time::Instant)>>,
    }

    #[async_trait]
    impl plexspaces_actor::ActorFactory for HangingStopFactory {
        async fn activate_virtual_actor(
            &self,
            _ctx: &plexspaces_actor::RequestContext,
            _actor_id: &ActorId,
        ) -> Result<(), plexspaces_actor::ActorFactoryError> {
            Err("not used".into())
        }

        async fn spawn_actor(
            &self,
            _ctx: &plexspaces_actor::RequestContext,
            _spec: &plexspaces_proto::actor::v1::ActorSpawnSpec,
            _facets: Vec<Box<dyn plexspaces_facet::Facet>>,
        ) -> Result<Arc<dyn plexspaces_actor::MessageSender>, plexspaces_actor::ActorFactoryError>
        {
            Err("not used".into())
        }

        async fn stop_actor(
            &self,
            _ctx: &plexspaces_actor::RequestContext,
            actor_id: &ActorId,
        ) -> Result<(), plexspaces_actor::ActorFactoryError> {
            self.stops
                .lock()
                .unwrap()
                .push((actor_id.to_string(), tokio::time::Instant::now()));
            std::future::pending().await
        }
    }

    impl HangingStopFactory {
        /// The stops begun so far: actor id and time since `t0`, in call order.
        fn stops_since(&self, t0: tokio::time::Instant) -> Vec<(String, Duration)> {
            self.stops
                .lock()
                .unwrap()
                .iter()
                .map(|(id, at)| (id.clone(), *at - t0))
                .collect()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn without_a_supervisor_the_limit_is_split_over_the_actors_whose_stop_hangs() {
        let locator = Arc::new(plexspaces_services::ServiceLocatorImpl::new());
        let factory = Arc::new(HangingStopFactory::default());
        locator.register_actor_factory(factory.clone()).await;
        let mut app = WasmApplication::new(
            "hung-app".to_string(),
            "1.0.0".to_string(),
            "hash".to_string(),
            create_test_runtime().await,
            None,
        );
        app.set_tenant_namespace("t".into(), "hung-app".into())
            .await
            .unwrap();
        *app.node.write().await = Some(Arc::new(LocatorNode(locator)));
        let first = ActorId::new("first", "Worker", "hung-app", "test-node")
            .unwrap()
            .to_string();
        let second = ActorId::new("second", "Worker", "hung-app", "test-node")
            .unwrap()
            .to_string();
        *app.spawned_actor_ids.write().await = vec![first.clone(), second.clone()];
        *app.is_running.write().await = true;
        let t0 = tokio::time::Instant::now();

        let failed = app
            .stop(Duration::from_secs(20))
            .await
            .unwrap_err()
            .to_string();

        assert!(failed.contains("not stopped within 10 s"), "{failed}");
        assert_eq!(
            factory.stops_since(t0),
            [(second, Duration::ZERO), (first, Duration::from_secs(10))],
            "each actor gets half of the limit, newest first"
        );
        assert_eq!(
            t0.elapsed(),
            Duration::from_secs(20),
            "the actors together stay within the limit"
        );
    }

    /// A supervised worker whose `terminate` never returns, so only the deadline stops it.
    fn hung_worker_spec(name: &str, namespace: &str) -> plexspaces_actor::ChildSpec {
        let id = ActorId::new(name, "Worker", namespace, "test-node").unwrap();
        let (child_id, namespace) = (id.clone(), namespace.to_string());
        let start_fn: plexspaces_actor::StartFn = Arc::new(move || {
            let (id, namespace) = (child_id.clone(), namespace.clone());
            Box::pin(async move {
                let mailbox = plexspaces_channel::mailbox::Mailbox::new(
                    plexspaces_channel::mailbox::MailboxConfig::default(),
                    id.to_string(),
                    String::new(),
                    String::new(),
                    None,
                    None,
                )
                .await
                .map_err(|e| plexspaces_actor::ActorError::InvalidState(e.to_string()))?;
                let context = plexspaces_actor::ActorContext::new(
                    "unassigned".to_string(),
                    FIXTURE_TENANT.to_string(),
                    namespace,
                    Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
                    None,
                );
                let actor = plexspaces_actor::ActorInstance::new(
                    id,
                    Box::new(plexspaces_actor::HangsOnTerminate::silent()),
                    mailbox,
                    context,
                );
                Ok(plexspaces_actor::StartedChild::Worker {
                    actor: Box::new(actor),
                })
            })
        });
        plexspaces_actor::ChildSpec::worker(id, start_fn)
    }

    #[tokio::test]
    async fn a_supervisor_phase_that_uses_the_whole_limit_leaves_the_fallback_no_time() {
        let locator = fixture_locator().await;
        let node: Arc<dyn ApplicationNode> = Arc::new(LocatorNode(locator.clone()));
        let mut app = fixture_app("fixture-hung-tree", None).await;
        app.start(node)
            .await
            .expect("the fixture application starts");
        let factory = Arc::new(HangingStopFactory::default());
        locator.register_actor_factory(factory.clone()).await;
        let supervisor = app
            .root_supervisor
            .get()
            .expect("a started tree has a supervisor");
        // A child whose stop never ends: the tree phase lasts until the limit, then force-stops it.
        supervisor
            .add_child(hung_worker_spec("hung", "fixture-hung-tree"))
            .await
            .unwrap();
        // Real time: the registry teardown does I/O, which a paused clock would skip over.
        let limit = Duration::from_secs(1);
        let t0 = tokio::time::Instant::now();

        let failed = app.stop(limit).await.unwrap_err();

        assert!(
            matches!(failed, ApplicationError::ShutdownFailed(_)),
            "{failed:?}"
        );
        let stops = factory.stops_since(t0);
        assert_eq!(stops.len(), 2, "the fallback still tries every actor");
        assert!(
            stops.iter().all(|(_, at)| *at >= limit),
            "the supervisor phase had the whole limit, so the fallback starts after it: {stops:?}"
        );
    }

    /// A node whose service locator holds the behavior registry the application cleans up.
    struct LocatorNode(Arc<dyn plexspaces_actor::ServiceLocator>);

    impl ApplicationNode for LocatorNode {
        fn id(&self) -> &str {
            "test-node"
        }
        fn listen_addr(&self) -> &str {
            "127.0.0.1:8000"
        }
        fn service_locator(&self) -> Option<Arc<dyn plexspaces_actor::ServiceLocator>> {
            Some(self.0.clone())
        }
    }

    #[tokio::test]
    async fn undeploy_cleanup_removes_only_the_classes_its_application_id_owns() {
        use plexspaces_actor::{BehaviorFactory, RequestContextExt, ServiceLocator};
        let locator = Arc::new(plexspaces_services::ServiceLocatorImpl::new());
        let registry = locator.get_behavior_registry().await.unwrap();
        // A namespace that is not the id, so an owner taken from the scope would not match.
        let scope =
            plexspaces_actor::RequestContext::new_without_auth("t".into(), "shared-ns".into());
        registry
            .register_simple(&scope, "mine", "worker", || async {
                Err(
                    plexspaces_actor::behavior_factory::BehaviorFactoryError::UnknownModule(
                        "unused".into(),
                    ),
                )
            })
            .await
            .unwrap();
        registry
            .register_simple(&scope, "another-app", "other", || async {
                Err(
                    plexspaces_actor::behavior_factory::BehaviorFactoryError::UnknownModule(
                        "unused".into(),
                    ),
                )
            })
            .await
            .unwrap();
        let mut app = WasmApplication::new(
            "mine".to_string(),
            "1.0.0".to_string(),
            "hash".to_string(),
            create_test_runtime().await,
            None,
        );
        app.set_tenant_namespace("t".into(), "shared-ns".into())
            .await
            .unwrap();
        *app.node.write().await = Some(Arc::new(LocatorNode(locator)));

        app.cleanup_for_undeploy().await.unwrap();

        assert!(!registry.is_registered(&scope, "worker").await);
        assert!(
            registry.is_registered(&scope, "other").await,
            "another owner's class stays"
        );
    }

    #[test]
    fn a_poisoned_instance_is_told_apart_from_a_plain_guest_failure() {
        use plexspaces_wasm_runtime::WasmError;
        let poisoned = WasmError::GuestTrapped("handle-message: unreachable".into());
        let plain = WasmError::ActorFunctionError("handler raised".into());

        assert!(matches!(
            behavior_error_of(&poisoned),
            BehaviorError::InstancePoisoned(_)
        ));
        let BehaviorError::ProcessingError(text) = behavior_error_of(&plain) else {
            panic!("a failure that leaves the instance usable must not restart it");
        };
        assert!(text.contains("handler raised"), "{text}");
    }

    #[tokio::test]
    async fn registering_classes_fails_when_the_locator_has_no_behavior_registry() {
        let node: Arc<dyn ApplicationNode> = Arc::new(LocatorNode(Arc::new(
            plexspaces_actor::TestServiceLocatorStub::new(),
        )));
        let app = app_declaring_class("no-registry", "class-a").await;

        let error = app
            .register_behaviors_from_supervisor_tree(node)
            .await
            .unwrap_err();

        assert!(
            error.to_string().contains("no behavior registry"),
            "{error}"
        );
        assert!(error.to_string().contains("no-registry"), "{error}");
    }

    #[tokio::test]
    async fn purge_reports_every_failing_store_and_still_runs_the_others() {
        use plexspaces_actor::{RequestContextExt, ServiceLocator};
        use plexspaces_test_utils::faulty_object_registry::{
            FaultyObjectRegistry, NullObjectRegistry,
        };
        use plexspaces_test_utils::purge_failures::{
            PurgeFailingActorService, PurgeFailingJournal,
        };
        let locator = Arc::new(plexspaces_services::ServiceLocatorImpl::new());
        locator
            .register_scoped_purge(Arc::new(PurgeFailingJournal))
            .await;
        locator
            .register_object_registry(Arc::new(
                FaultyObjectRegistry::over(Arc::new(NullObjectRegistry)).failing_unregister_all(),
            ))
            .await;
        locator
            .register_actor_service(Arc::new(PurgeFailingActorService))
            .await;
        let locator: Arc<dyn ServiceLocator> = locator;
        let ctx = plexspaces_actor::RequestContext::new_without_auth("t".into(), "ns".into());
        let mut errors = Vec::new();

        let purged = WasmApplication::purge_scoped_state(&locator, &ctx, "ns", &mut errors).await;

        assert_eq!(purged, (0, 0, 0));
        assert_eq!(errors.len(), 3, "{errors:?}");
        assert!(
            errors[0].contains("purge journal namespace: "),
            "{errors:?}"
        );
        assert!(errors[0].contains("journal unavailable"), "{errors:?}");
        assert!(
            errors[1].contains("unregister object registry entries: "),
            "{errors:?}"
        );
        assert!(errors[1].contains("registry unavailable"), "{errors:?}");
        assert!(errors[2].contains("purge shard groups: "), "{errors:?}");
        assert!(errors[2].contains("shard groups unavailable"), "{errors:?}");
    }

    /// An application whose supervisor spec has one child of class `class`.
    async fn app_declaring_class(id: &str, class: &str) -> WasmApplication {
        use plexspaces_proto::supervision::v1::{ChildSpec, SupervisorSpec};
        let spec = ApplicationSpec {
            name: id.to_string(),
            supervisor: Some(SupervisorSpec {
                children: vec![ChildSpec {
                    actor_identity: Some(plexspaces_proto::common::v1::ActorIdentity {
                        name: format!("{class}-1"),
                        actor_type: class.to_string(),
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        let app = WasmApplication::new(
            id.to_string(),
            "1.0.0".to_string(),
            "hash".to_string(),
            create_test_runtime().await,
            Some(spec),
        );
        app.set_tenant_namespace("t".into(), id.into())
            .await
            .unwrap();
        app
    }

    #[tokio::test]
    async fn two_applications_register_their_classes_in_their_own_scopes() {
        use plexspaces_actor::{BehaviorFactory, RequestContextExt, ServiceLocator};
        let locator = Arc::new(plexspaces_services::ServiceLocatorImpl::new());
        let node: Arc<dyn ApplicationNode> = Arc::new(LocatorNode(locator.clone()));
        let first = app_declaring_class("app-a", "class-a").await;
        let second = app_declaring_class("app-b", "class-b").await;

        let (a, b) = tokio::join!(
            first.register_behaviors_from_supervisor_tree(node.clone()),
            second.register_behaviors_from_supervisor_tree(node.clone()),
        );

        a.unwrap();
        b.unwrap();
        let registry = locator.get_behavior_registry().await.unwrap();
        let scope_a =
            plexspaces_actor::RequestContext::new_without_auth("t".into(), "app-a".into());
        let scope_b =
            plexspaces_actor::RequestContext::new_without_auth("t".into(), "app-b".into());
        assert!(registry.is_registered(&scope_a, "class-a").await);
        assert!(registry.is_registered(&scope_b, "class-b").await);
        assert!(!registry.is_registered(&scope_a, "class-b").await);
        assert!(!registry.is_registered(&scope_b, "class-a").await);
    }

    const FIXTURE_TENANT: &str = "fixture-tenant";

    /// A child of the committed dispatch fixture: `name` is the instance, `class` its actor class.
    fn fixture_child(name: &str, class: &str) -> plexspaces_proto::supervision::v1::ChildSpec {
        plexspaces_proto::supervision::v1::ChildSpec {
            actor_identity: Some(plexspaces_proto::common::v1::ActorIdentity {
                name: name.to_string(),
                actor_type: class.to_string(),
            }),
            role: name.to_string(),
            behavior_kind: Some("GenServer".to_string()),
            ..Default::default()
        }
    }

    /// An application over the committed dispatch fixture, whose module is loaded in the runtime
    /// unless `module_hash` names another one; it has a `PingActor` and an `EchoActor` child.
    async fn fixture_app(id: &str, module_hash: Option<&str>) -> WasmApplication {
        fixture_app_with(id, module_hash, SupervisorSpec::default()).await
    }

    /// Like [`fixture_app`], with the strategy and restart budget of `supervisor` (its children
    /// are the fixture's).
    async fn fixture_app_with(
        id: &str,
        module_hash: Option<&str>,
        supervisor: SupervisorSpec,
    ) -> WasmApplication {
        let runtime = WasmRuntime::new().await.expect("runtime");
        let loaded = runtime
            .load_module(
                id,
                "1.0.0",
                plexspaces_test_utils::fixtures::dispatch_test_wasm_bytes(),
            )
            .await
            .expect("the committed fixture compiles");
        let spec = ApplicationSpec {
            name: id.to_string(),
            supervisor: Some(SupervisorSpec {
                children: vec![
                    fixture_child("ping", "PingActor"),
                    fixture_child("echo", "EchoActor"),
                ],
                ..supervisor
            }),
            ..Default::default()
        };
        let app = WasmApplication::new(
            id.to_string(),
            "1.0.0".to_string(),
            module_hash.unwrap_or(&loaded.hash).to_string(),
            Arc::new(runtime),
            Some(spec),
        );
        app.set_tenant_namespace(FIXTURE_TENANT.into(), id.into())
            .await
            .unwrap();
        app
    }

    async fn fixture_locator() -> Arc<plexspaces_services::ServiceLocatorImpl> {
        let locator =
            plexspaces_node::create_default_service_locator(Some("test-node".to_string()), None)
                .await
                .expect("default service locator");
        // The node registers this service itself at startup; guest instances need it.
        locator
            .register_channel_service(Arc::new(plexspaces_channel::ChannelServiceImpl::new()))
            .await;
        locator
    }

    /// Init payload the registry hands a class constructor, as the supervisor derives it.
    fn fixture_init_payload(id: &str, name: &str, class: &str) -> Vec<u8> {
        let spawn_spec = plexspaces_proto::actor::v1::ActorSpawnSpec {
            identity: Some(plexspaces_proto::common::v1::ActorIdentity {
                name: name.to_string(),
                actor_type: class.to_string(),
            }),
            role: name.to_string(),
            ..Default::default()
        };
        let actor_id = ActorId::new(name, class, id, "test-node").unwrap();
        plexspaces_actor::wasm_init_payload(&spawn_spec, &actor_id)
    }

    #[tokio::test]
    async fn started_ping_and_echo_children_answer_from_the_real_fixture() {
        use plexspaces_actor::{RequestContext, RequestContextExt};
        let locator = fixture_locator().await;
        let node: Arc<dyn ApplicationNode> = Arc::new(LocatorNode(locator.clone()));
        let mut app = fixture_app("fixture-ask", None).await;
        app.start(node)
            .await
            .expect("the fixture application starts");

        let registry = locator.actor_registry().await.expect("actor registry");
        let ctx = RequestContext::new_without_auth(FIXTURE_TENANT.into(), "fixture-ask".into());
        let ask = |name: &str, class: &str, payload: &str| {
            let registry = registry.clone();
            let ctx = ctx.clone();
            let target = ActorId::new(name, class, "fixture-ask", "test-node").unwrap();
            let message = plexspaces_test_utils::messages::create_call_message(payload);
            async move {
                let reply = registry
                    .ask(&ctx, &target, message, Duration::from_secs(60))
                    .await
                    .expect("the actor replies");
                serde_json::from_slice::<serde_json::Value>(&reply.payload).expect("JSON reply")
            }
        };

        assert_eq!(
            ask("ping", "PingActor", r#"{"op":"ping"}"#).await,
            serde_json::json!({"pong": true, "count": 1})
        );
        assert_eq!(
            ask("ping", "PingActor", r#"{"op":"ping"}"#).await,
            serde_json::json!({"pong": true, "count": 2})
        );
        assert_eq!(
            ask("echo", "EchoActor", r#"{"op":"echo","message":"hello"}"#).await,
            serde_json::json!({"echoed": "hello"})
        );
        app.stop(STOP_LIMIT).await.expect("stop");
    }

    /// A one-for-one tree that allows `max_restarts` restarts per minute.
    fn one_for_one(max_restarts: u32) -> SupervisorSpec {
        use plexspaces_proto::supervision::v1::SupervisionStrategy as Strategy;
        SupervisorSpec {
            strategy: Strategy::SupervisionStrategyOneForOne.into(),
            max_restarts,
            max_restart_window: Some(prost_types::Duration {
                seconds: 60,
                nanos: 0,
            }),
            ..Default::default()
        }
    }

    /// The next event of `kind`, skipping the others (a hang guard is the test timeout).
    async fn next_event(
        events: &mut tokio::sync::broadcast::Receiver<
            plexspaces_proto::supervision::v1::SupervisorEvent,
        >,
        kind: plexspaces_proto::supervision::v1::SupervisorEventType,
    ) -> plexspaces_proto::supervision::v1::SupervisorEvent {
        let wanted = kind as i32;
        let wait = async {
            loop {
                let event = events
                    .recv()
                    .await
                    .expect("the supervisor event stream is open");
                if event.event_type == wanted {
                    return event;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(60), wait)
            .await
            .expect("the supervisor event arrives")
    }

    #[tokio::test]
    async fn a_crashed_wasm_child_is_restarted_with_fresh_state_and_reported() {
        use plexspaces_actor::{RequestContext, RequestContextExt};
        use plexspaces_proto::supervision::v1::SupervisorEventType as Event;
        let locator = fixture_locator().await;
        let node: Arc<dyn ApplicationNode> = Arc::new(LocatorNode(locator.clone()));
        let mut app = fixture_app_with("fixture-restart", None, one_for_one(5)).await;
        let mut events = app.subscribe_supervisor_events();
        app.start(node)
            .await
            .expect("the fixture application starts");
        let registry = locator.actor_registry().await.expect("actor registry");
        let ctx = RequestContext::new_without_auth(FIXTURE_TENANT.into(), "fixture-restart".into());
        let ping = ActorId::new("ping", "PingActor", "fixture-restart", "test-node").unwrap();
        let count = || {
            let (registry, ctx, ping) = (registry.clone(), ctx.clone(), ping.clone());
            async move {
                let message =
                    plexspaces_test_utils::messages::create_call_message(r#"{"op":"ping"}"#);
                let reply = registry
                    .ask(&ctx, &ping, message, Duration::from_secs(60))
                    .await
                    .unwrap();
                serde_json::from_slice::<serde_json::Value>(&reply.payload).unwrap()["count"]
                    .clone()
            }
        };
        assert_eq!(count().await, serde_json::json!(1));
        assert_eq!(count().await, serde_json::json!(2));

        let supervisor = app
            .root_supervisor
            .get()
            .expect("a started tree has a supervisor");
        supervisor
            .handle_failure(&ping, "boom".to_string(), None)
            .await
            .expect("restarted");

        let restarted = next_event(&mut events, Event::SupervisorEventChildRestarted).await;
        assert_eq!(restarted.actor_id, ping.to_string());
        assert_eq!(restarted.restart_count, 1);
        assert_eq!(
            count().await,
            serde_json::json!(1),
            "the replacement starts from a fresh state"
        );
        let children = app.supervised_children().await;
        let ping_info = children
            .iter()
            .find(|child| child.child_id == ping.to_string())
            .expect("ping is supervised");
        assert_eq!(ping_info.restart_count, 1);
        assert!(children
            .iter()
            .all(|child| child.child_id == ping.to_string() || child.restart_count == 0));
        app.stop(STOP_LIMIT).await.expect("stop");
    }

    /// The app's declared children replaced by `children`.
    fn declare_children(
        app: &mut WasmApplication,
        children: Vec<plexspaces_proto::supervision::v1::ChildSpec>,
    ) {
        let supervisor = app
            .spec
            .as_mut()
            .and_then(|s| s.supervisor.as_mut())
            .expect("a tree");
        supervisor.children = children;
    }

    fn nested_supervisor_child(
        name: &str,
        children: Vec<plexspaces_proto::supervision::v1::ChildSpec>,
    ) -> plexspaces_proto::supervision::v1::ChildSpec {
        plexspaces_proto::supervision::v1::ChildSpec {
            role: "supervisor".to_string(),
            behavior_kind: None,
            supervisor: Some(SupervisorSpec {
                children,
                ..one_for_one(5)
            }),
            ..fixture_child(name, "Supervisor")
        }
    }

    #[tokio::test]
    async fn a_wasm_application_runs_a_nested_supervisor_with_its_own_children() {
        let locator = fixture_locator().await;
        let node: Arc<dyn ApplicationNode> = Arc::new(LocatorNode(locator));
        let mut app = fixture_app_with("fixture-nested", None, one_for_one(5)).await;
        declare_children(
            &mut app,
            vec![
                fixture_child("ping", "PingActor"),
                nested_supervisor_child("inner", vec![fixture_child("echo", "EchoActor")]),
            ],
        );
        app.start(node).await.expect("the nested tree starts");

        let root = app.root_supervisor.get().expect("a root supervisor");
        let count = root.count_children().await;
        assert_eq!((count.actors, count.supervisors), (1, 1));
        assert_eq!(
            app.spawned_actor_ids.read().await.len(),
            2,
            "both workers run"
        );
        app.stop(STOP_LIMIT).await.expect("stop");
    }

    #[tokio::test]
    async fn a_wasm_tree_that_declares_a_child_twice_is_refused_before_any_child_starts() {
        let locator = fixture_locator().await;
        let node: Arc<dyn ApplicationNode> = Arc::new(LocatorNode(locator));
        let mut app = fixture_app("fixture-twice", None).await;
        declare_children(
            &mut app,
            vec![
                fixture_child("ping", "PingActor"),
                fixture_child("ping", "PingActor"),
            ],
        );

        let refused = app.start(node).await.unwrap_err().to_string();

        assert!(refused.contains("twice"), "{refused}");
        assert!(app.spawned_actor_ids.read().await.is_empty());
    }

    #[tokio::test]
    async fn a_wasm_tree_nested_past_the_node_depth_limit_is_refused_before_any_child_starts() {
        let locator = fixture_locator().await;
        let node: Arc<dyn ApplicationNode> = Arc::new(LocatorNode(locator));
        let mut app = fixture_app("fixture-deep", None).await;
        let mut children = vec![fixture_child("ping", "PingActor")];
        for level in 0..=crate::child_spec_util::TreeLimits::default().max_depth {
            children = vec![nested_supervisor_child(&format!("s{level}"), children)];
        }
        declare_children(&mut app, children);

        let refused = app.start(node).await.unwrap_err().to_string();

        assert!(
            refused.contains("nests supervisors deeper than"),
            "{refused}"
        );
        assert!(app.spawned_actor_ids.read().await.is_empty());
    }

    #[tokio::test]
    async fn a_started_wasm_tree_exposes_its_failure_latch_and_is_healthy_until_it_trips() {
        let locator = fixture_locator().await;
        let node: Arc<dyn ApplicationNode> = Arc::new(LocatorNode(locator));
        let mut app = fixture_app("fixture-latch", None).await;
        assert!(app.tree_failure().await.is_none(), "no tree before start");
        app.start(node).await.expect("start");

        let failure = app
            .tree_failure()
            .await
            .expect("a started tree has a latch");

        assert!(!*failure.borrow());
        assert_eq!(app.health_check().await, HealthStatus::HealthStatusHealthy);
        app.stop(STOP_LIMIT).await.expect("stop");
    }

    #[tokio::test]
    async fn a_wasm_child_over_its_restart_budget_is_not_restarted_and_the_overrun_is_reported() {
        use plexspaces_proto::supervision::v1::SupervisorEventType as Event;
        let locator = fixture_locator().await;
        let node: Arc<dyn ApplicationNode> = Arc::new(LocatorNode(locator));
        let mut app = fixture_app_with("fixture-budget", None, one_for_one(1)).await;
        let mut events = app.subscribe_supervisor_events();
        app.start(node)
            .await
            .expect("the fixture application starts");
        let echo = ActorId::new("echo", "EchoActor", "fixture-budget", "test-node").unwrap();
        let supervisor = app
            .root_supervisor
            .get()
            .expect("a started tree has a supervisor");

        supervisor
            .handle_failure(&echo, "first".to_string(), None)
            .await
            .expect("within the budget");
        let outcome = supervisor
            .handle_failure(&echo, "second".to_string(), None)
            .await;

        assert!(
            matches!(
                outcome,
                Err(plexspaces_actor::SupervisorError::MaxRestartsExceeded)
            ),
            "{outcome:?}"
        );
        assert_eq!(
            next_event(&mut events, Event::SupervisorEventMaxRestartsExceeded)
                .await
                .actor_id,
            echo.to_string()
        );
        assert!(
            *app.tree_failure().await.expect("latch").borrow(),
            "the spent budget latches"
        );
        assert_eq!(
            app.health_check().await,
            HealthStatus::HealthStatusUnhealthy
        );
        app.stop(STOP_LIMIT).await.expect("stop");
    }

    #[tokio::test]
    async fn the_supervisor_event_stream_and_child_list_are_empty_before_the_tree_starts() {
        let app = fixture_app("fixture-idle", None).await;
        let mut events = app.subscribe_supervisor_events();

        assert!(app.supervised_children().await.is_empty());
        assert!(matches!(
            events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn the_class_factory_builds_each_fixture_class() {
        use plexspaces_actor::{
            BehaviorFactory, RequestContext, RequestContextExt, ServiceLocator,
        };
        let locator = fixture_locator().await;
        let node: Arc<dyn ApplicationNode> = Arc::new(LocatorNode(locator.clone()));
        let app = fixture_app("fixture-factory", None).await;
        app.register_behaviors_from_supervisor_tree(node)
            .await
            .unwrap();
        let registry = locator.get_behavior_registry().await.unwrap();
        let scope =
            RequestContext::new_without_auth(FIXTURE_TENANT.into(), "fixture-factory".into());

        for (name, class) in [("ping", "PingActor"), ("echo", "EchoActor")] {
            let payload = fixture_init_payload("fixture-factory", name, class);
            let actor = registry
                .create(&scope, class, &payload)
                .await
                .expect("class builds");
            assert_eq!(
                actor.behavior_type(),
                BehaviorType::Custom(class.to_string())
            );
            assert_eq!(actor.behavior_kind(), BehaviorType::GenServer);
        }
    }

    /// The manager rolls a failed start back with `stop`: the child that started before the
    /// failing one must be found and stopped, not left running until an undeploy.
    #[tokio::test]
    async fn stop_after_a_failed_start_stops_the_children_started_before_the_failure() {
        // A tenant cap of one actor: ping starts, echo is refused.
        let release = plexspaces_proto::node::v1::ReleaseSpec {
            node: Some(plexspaces_proto::node::v1::NodeConfig {
                actor_quota: Some(plexspaces_proto::node::v1::ActorQuota {
                    default_max_actors: 1,
                    tenant_overrides: Default::default(),
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let locator = plexspaces_node::create_default_service_locator(
            Some("test-node".to_string()),
            Some(release),
        )
        .await
        .expect("default service locator");
        locator
            .register_channel_service(Arc::new(plexspaces_channel::ChannelServiceImpl::new()))
            .await;
        let node: Arc<dyn ApplicationNode> = Arc::new(LocatorNode(locator.clone()));
        let mut app = fixture_app("fixture-failed-start", None).await;

        app.start(node).await.unwrap_err();
        assert_eq!(
            app.spawned_actor_ids.read().await.len(),
            1,
            "ping started before the failure"
        );

        app.stop(STOP_LIMIT)
            .await
            .expect("stop cleans up the failed start");

        assert!(app.spawned_actor_ids.read().await.is_empty());
        let again = app.stop(STOP_LIMIT).await.unwrap_err();
        assert!(
            matches!(again, ApplicationError::InvalidState { .. }),
            "{again}"
        );
    }

    #[tokio::test]
    async fn an_unknown_class_is_refused_by_name() {
        use plexspaces_actor::{
            BehaviorFactory, BehaviorFactoryError, RequestContext, RequestContextExt,
            ServiceLocator,
        };
        let locator = fixture_locator().await;
        let node: Arc<dyn ApplicationNode> = Arc::new(LocatorNode(locator.clone()));
        let app = fixture_app("fixture-unknown", None).await;
        app.register_behaviors_from_supervisor_tree(node)
            .await
            .unwrap();
        let registry = locator.get_behavior_registry().await.unwrap();
        let scope =
            RequestContext::new_without_auth(FIXTURE_TENANT.into(), "fixture-unknown".into());

        let refused = registry.create(&scope, "NoSuchActor", &[]).await.err();

        assert!(
            matches!(
                &refused,
                Some(BehaviorFactoryError::UnknownModule(class)) if class == "NoSuchActor"
            ),
            "got {refused:?}"
        );
    }

    #[tokio::test]
    async fn a_module_missing_from_the_runtime_fails_the_class_by_hash() {
        use plexspaces_actor::{
            BehaviorFactory, BehaviorFactoryError, RequestContext, RequestContextExt,
            ServiceLocator,
        };
        let locator = fixture_locator().await;
        let node: Arc<dyn ApplicationNode> = Arc::new(LocatorNode(locator.clone()));
        let app = fixture_app("fixture-missing", Some("missing-hash")).await;
        app.register_behaviors_from_supervisor_tree(node)
            .await
            .unwrap();
        let registry = locator.get_behavior_registry().await.unwrap();
        let scope =
            RequestContext::new_without_auth(FIXTURE_TENANT.into(), "fixture-missing".into());
        let payload = fixture_init_payload("fixture-missing", "ping", "PingActor");

        let refused = registry.create(&scope, "PingActor", &payload).await.err();

        let Some(BehaviorFactoryError::CreationFailed(class, reason)) = refused else {
            panic!("expected CreationFailed, got {refused:?}");
        };
        assert_eq!(class, "PingActor");
        assert!(
            reason.ends_with("WASM module not found: missing-hash"),
            "{reason}"
        );
    }

    #[tokio::test]
    async fn a_terminated_guest_releases_the_monitors_its_instance_holds() {
        use plexspaces_actor::{ActorContext, ExitReason, ServiceLocator};
        let locator = fixture_locator().await;
        let node: Arc<dyn ApplicationNode> = Arc::new(LocatorNode(locator.clone()));
        let mut app = fixture_app("fixture-monitors", None).await;
        app.start(node.clone())
            .await
            .expect("the fixture application starts");
        // Two started children; the watcher must be registered, so a second instance of the
        // fixture borrows the first child's identity.
        let target = ActorId::new("echo", "EchoActor", "fixture-monitors", "test-node").unwrap();
        let watcher = ActorId::new("ping", "PingActor", "fixture-monitors", "test-node").unwrap();
        let scope = ChildBuildScope {
            runtime: app.runtime.clone(),
            module_hash: app.module_hash().to_string(),
            tenant_id: FIXTURE_TENANT.to_string(),
            namespace: "fixture-monitors".to_string(),
            timer_pool: Arc::default(),
            grant: app.grant(),
            durability: GuestDurability::default(),
        };
        let instance = WasmApplication::create_wasm_instance_for_behavior(
            node,
            &plexspaces_proto::actor::v1::ActorSpawnSpec::default(),
            scope,
            &watcher.to_string(),
            &fixture_init_payload("fixture-monitors", "ping", "PingActor"),
        )
        .await
        .expect("the watcher instance builds");
        let host = instance.host_functions().await;
        let first = host
            .monitor_actor(&watcher.to_string(), &target.to_string())
            .await
            .unwrap();
        let second = host
            .monitor_actor(&watcher.to_string(), &target.to_string())
            .await
            .unwrap();
        assert_eq!((first, second), (1, 2));
        let mut behavior = WasmActorBehavior {
            instance: instance.clone(),
            actor_type: "PingActor".to_string(),
            behavior_kind: plexspaces_actor::BehaviorType::GenServer,
            is_replaying: Arc::default(),
        };
        let ctx = ActorContext::new(
            "test-node".to_string(),
            FIXTURE_TENANT.to_string(),
            "fixture-monitors".to_string(),
            Arc::new(plexspaces_actor::TestServiceLocatorStub::new()) as Arc<dyn ServiceLocator>,
            None,
        );

        behavior.terminate(&ctx, &ExitReason::Normal).await.unwrap();

        for monitor_ref in [first, second] {
            assert_eq!(
                host.demonitor_actor(&watcher.to_string(), monitor_ref)
                    .await,
                Err(format!("Monitor reference {monitor_ref} not found"))
            );
        }
        app.stop(STOP_LIMIT).await.expect("stop");
    }

    #[tokio::test]
    async fn a_truncated_fixture_does_not_compile() {
        let runtime = WasmRuntime::new().await.expect("runtime");
        let bytes = plexspaces_test_utils::fixtures::dispatch_test_wasm_bytes();

        let refused = runtime
            .load_module("corrupt", "1.0.0", &bytes[..64])
            .await
            .err();

        assert!(
            matches!(&refused, Some(plexspaces_wasm_runtime::WasmError::CompilationError(msg))
                if msg == "failed to compile WebAssembly component: failed to parse WebAssembly module"),
            "got {refused:?}"
        );
    }

    fn message_with(message_type: &str, headers: &[(&str, &str)], payload: &[u8]) -> Message {
        Message {
            message_type: message_type.to_string(),
            payload: payload.to_vec(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn the_dispatch_type_is_the_alarm_marker_for_an_alarm() {
        let message = message_with("call", &[], br#"{"op":"ping"}"#);

        assert_eq!(
            dispatch_message_type(&message, true),
            plexspaces_wasm_runtime::ALARM
        );
    }

    #[test]
    fn the_dispatch_type_prefers_the_payload_then_the_header_then_the_envelope() {
        let by_payload = message_with("call", &[("x-message-type", "h")], br#"{"op":"ping"}"#);
        let by_header = message_with("call", &[("x-message-type", "h")], b"");
        let by_cased_header = message_with("call", &[("X-Message-Type", "H")], b"");
        let by_envelope = message_with("call", &[], b"");

        assert_eq!(dispatch_message_type(&by_payload, false), "ping");
        assert_eq!(dispatch_message_type(&by_header, false), "h");
        assert_eq!(dispatch_message_type(&by_cased_header, false), "H");
        assert_eq!(dispatch_message_type(&by_envelope, false), "call");
    }

    #[test]
    fn an_empty_dispatch_type_is_a_cast() {
        assert_eq!(
            dispatch_message_type(&message_with("", &[], b""), false),
            "cast"
        );
    }

    #[test]
    fn an_empty_supervisor_spec_reply_means_no_tree() {
        assert_eq!(decode_supervisor_spec(&[]).unwrap(), None);
    }

    #[test]
    fn a_garbage_supervisor_spec_reply_is_refused() {
        let refused = decode_supervisor_spec(&[0xff, 0xff, 0xff]).unwrap_err();

        assert!(
            matches!(refused, ApplicationError::ConfigError(_)),
            "{refused}"
        );
        let text = refused.to_string();
        assert!(
            text.contains("Failed to parse SupervisorSpec protobuf"),
            "{text}"
        );
    }

    fn spawn_spec_with_role(role: &str, name: &str) -> plexspaces_proto::actor::v1::ActorSpawnSpec {
        plexspaces_proto::actor::v1::ActorSpawnSpec {
            role: role.to_string(),
            identity: Some(plexspaces_proto::common::v1::ActorIdentity {
                name: name.to_string(),
                actor_type: "Shared".to_string(),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn a_class_with_several_specs_is_resolved_by_the_role_of_the_init_payload() {
        let specs = [
            spawn_spec_with_role("a", "one"),
            spawn_spec_with_role("b", "two"),
        ];

        let chosen = select_spawn_spec(&specs, br#"{"role":"b"}"#, "Shared").unwrap();

        assert_eq!(chosen.role, "b");
    }

    #[test]
    fn a_class_with_several_specs_and_no_role_is_ambiguous() {
        let specs = [
            spawn_spec_with_role("a", "one"),
            spawn_spec_with_role("b", "two"),
        ];

        let refused = select_spawn_spec(&specs, b"{}", "Shared")
            .unwrap_err()
            .to_string();

        assert!(
            refused.contains("Ambiguous behavior class 'Shared' across 2 specs"),
            "{refused}"
        );
    }

    #[test]
    fn a_role_that_no_spec_of_the_class_has_is_refused() {
        let specs = [
            spawn_spec_with_role("a", "one"),
            spawn_spec_with_role("b", "two"),
        ];

        let refused = select_spawn_spec(&specs, br#"{"role":"c"}"#, "Shared")
            .unwrap_err()
            .to_string();

        let expected = "No spec for behavior class 'Shared' matches role 'c'";
        assert!(refused.contains(expected), "{refused}");
    }

    #[tokio::test]
    async fn a_node_without_a_service_locator_registers_no_behaviors() {
        let app = app_declaring_class("app-no-locator", "class-x").await;

        app.register_behaviors_from_supervisor_tree(Arc::new(MockApplicationNode))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn an_application_without_a_tree_registers_no_behaviors() {
        use plexspaces_actor::{BehaviorFactory, RequestContextExt, ServiceLocator};
        let locator = Arc::new(plexspaces_services::ServiceLocatorImpl::new());
        let node: Arc<dyn ApplicationNode> = Arc::new(LocatorNode(locator.clone()));
        let app = WasmApplication::new(
            "no-tree".to_string(),
            "1.0.0".to_string(),
            "missing-hash".to_string(),
            create_test_runtime().await,
            None,
        );
        app.set_tenant_namespace("t".into(), "no-tree".into())
            .await
            .unwrap();

        app.register_behaviors_from_supervisor_tree(node)
            .await
            .unwrap();

        let registry = locator.get_behavior_registry().await.unwrap();
        let scope =
            plexspaces_actor::RequestContext::new_without_auth("t".into(), "no-tree".into());
        assert!(!registry.is_registered(&scope, "no-tree").await);
    }

    #[tokio::test]
    async fn a_refused_class_leaves_none_of_the_applications_classes_registered() {
        use plexspaces_actor::{BehaviorFactory, RequestContextExt, ServiceLocator};
        let locator = Arc::new(plexspaces_services::ServiceLocatorImpl::new());
        let node: Arc<dyn ApplicationNode> = Arc::new(LocatorNode(locator.clone()));
        let owner = app_declaring_class("owner-app", "taken").await;
        owner
            .register_behaviors_from_supervisor_tree(node.clone())
            .await
            .unwrap();
        // The same scope as the owner, so the class "taken" is refused as owned by another.
        let rival = app_declaring_class("rival-app", "taken").await;
        rival
            .set_tenant_namespace("t".into(), "owner-app".into())
            .await
            .unwrap();

        let refused = rival
            .register_behaviors_from_supervisor_tree(node)
            .await
            .unwrap_err();

        let text = refused.to_string();
        assert!(
            text.contains("Cannot register behavior class 'taken'"),
            "{text}"
        );
        let registry = locator.get_behavior_registry().await.unwrap();
        let scope =
            plexspaces_actor::RequestContext::new_without_auth("t".into(), "owner-app".into());
        assert!(
            registry.is_registered(&scope, "taken").await,
            "the owner keeps its class"
        );
    }

    /// An application with no node, for the failures of `stop` that need none.
    async fn running_app_with_actors(ids: &[&str]) -> WasmApplication {
        let app = app_declaring_class("stop-app", "class-x").await;
        *app.spawned_actor_ids.write().await = ids.iter().map(|id| id.to_string()).collect();
        *app.is_running.write().await = true;
        app
    }

    #[tokio::test]
    async fn a_not_found_stop_error_means_the_actor_already_stopped() {
        let app = running_app_with_actors(&[]).await;

        let gone = plexspaces_actor::ActorFactoryError::NotFound("a".to_string());
        assert!(app.stop_error_outcome(&gone, "a").is_ok());
        let mailbox = plexspaces_actor::ActorFactoryError::Other("mailbox closed".to_string());
        let refused = app.stop_error_outcome(&mailbox, "a").unwrap_err();
        assert!(
            matches!(&refused, ApplicationError::ActorStopFailed(id, why)
                if id == "a" && why.contains("mailbox closed")),
            "{refused}"
        );
    }

    #[tokio::test]
    async fn stopping_an_actor_needs_the_node_the_factory_and_a_canonical_id() {
        let app = running_app_with_actors(&[]).await;
        let id = ActorId::new("w", "Worker", "stop-app", "test-node")
            .unwrap()
            .to_string();
        let no_node = app
            .stop_actor_gracefully(&id, 1, 1, STOP_LIMIT)
            .await
            .unwrap_err();
        assert!(
            no_node.to_string().contains("Node reference not available"),
            "{no_node}"
        );

        *app.node.write().await = Some(Arc::new(MockApplicationNode));
        let no_locator = app
            .stop_actor_gracefully(&id, 1, 1, STOP_LIMIT)
            .await
            .unwrap_err();
        let text = no_locator.to_string();
        assert!(
            text.contains("ServiceLocator not available from node"),
            "{text}"
        );

        let locator = Arc::new(plexspaces_services::ServiceLocatorImpl::new());
        *app.node.write().await = Some(Arc::new(LocatorNode(locator.clone())));
        let no_factory = app
            .stop_actor_gracefully(&id, 1, 1, STOP_LIMIT)
            .await
            .unwrap_err();
        assert!(
            no_factory
                .to_string()
                .contains("ActorFactory not available"),
            "{no_factory}"
        );

        let factory = crate::test_stop_factory::RecordingStopFactory::default();
        locator.register_actor_factory(Arc::new(factory)).await;
        let bad_id = app
            .stop_actor_gracefully("not-canonical", 1, 1, STOP_LIMIT)
            .await
            .unwrap_err();
        assert!(
            bad_id.to_string().contains("Invalid canonical actor ID"),
            "{bad_id}"
        );
    }

    #[tokio::test]
    async fn stop_reports_every_actor_it_could_not_stop_and_still_ends_the_application() {
        let mut app = running_app_with_actors(&["first", "second"]).await;

        let failed = app.stop(STOP_LIMIT).await.unwrap_err().to_string();

        assert!(failed.contains("Errors during shutdown: "), "{failed}");
        assert!(failed.contains("Failed to stop actor 'second'"), "{failed}");
        assert!(failed.contains("Failed to stop actor 'first'"), "{failed}");
        assert_eq!(
            app.health_check().await,
            HealthStatus::HealthStatusUnhealthy
        );
        assert!(app.spawned_actor_ids.read().await.is_empty());
    }

    #[tokio::test]
    async fn undeploy_cleanup_needs_the_node_its_locator_and_a_tenant() {
        let mut app = app_declaring_class("undeploy-app", "class-x").await;
        let no_node = app.cleanup_for_undeploy().await.unwrap_err();
        assert!(
            no_node.to_string().contains("Node reference not set"),
            "{no_node}"
        );

        *app.node.write().await = Some(Arc::new(MockApplicationNode));
        let no_locator = app.cleanup_for_undeploy().await.unwrap_err();
        assert!(
            no_locator
                .to_string()
                .contains("ServiceLocator not available"),
            "{no_locator}"
        );

        let mut untenanted = WasmApplication::new(
            "untenanted".into(),
            "1.0.0".into(),
            "hash".into(),
            create_test_runtime().await,
            None,
        );
        let locator = Arc::new(plexspaces_services::ServiceLocatorImpl::new());
        *untenanted.node.write().await = Some(Arc::new(LocatorNode(locator)));
        let no_tenant = untenanted.cleanup_for_undeploy().await.unwrap_err();
        assert!(
            matches!(no_tenant, ApplicationError::ConfigError(_)),
            "{no_tenant:?}"
        );
    }

    #[tokio::test]
    async fn undeploy_cleanup_cancels_the_pending_timers_even_when_it_then_fails() {
        let mut app = app_declaring_class("timer-app", "class-x").await;
        let (alive_tx, alive_rx) = tokio::sync::oneshot::channel::<()>();
        let timer = tokio::spawn(async move {
            let _alive = alive_tx;
            std::future::pending::<()>().await;
        });
        app.shared_timer_pool.lock().unwrap().push(timer);

        app.cleanup_for_undeploy().await.unwrap_err();

        let dropped = alive_rx.await.unwrap_err();
        assert_eq!(
            dropped.to_string(),
            "channel closed",
            "the aborted timer task dropped its sender"
        );
        assert!(app.shared_timer_pool.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn stopping_live_actors_without_a_factory_is_recorded_as_one_failure() {
        use plexspaces_actor::RequestContextExt;
        let app = app_declaring_class("live-app", "class-x").await;
        let locator: Arc<dyn plexspaces_actor::ServiceLocator> =
            Arc::new(plexspaces_services::ServiceLocatorImpl::new());
        let ctx = plexspaces_actor::RequestContext::new_without_auth("t".into(), "live-app".into());
        let live = [ActorId::new("w", "Worker", "live-app", "test-node").unwrap()];
        let mut errors = Vec::new();

        let stopped = app
            .stop_live_actors(&locator, &ctx, "live-app", &live, &mut errors)
            .await;

        assert_eq!(stopped, 0);
        assert_eq!(errors, ["ActorFactory not available from ServiceLocator"]);
    }

    #[tokio::test]
    async fn a_live_actor_that_will_not_stop_fails_the_undeploy_cleanup_with_every_step_named() {
        let locator = fixture_locator().await;
        let node: Arc<dyn ApplicationNode> = Arc::new(LocatorNode(locator.clone()));
        let mut app = fixture_app("fixture-undeploy", None).await;
        app.start(node)
            .await
            .expect("the fixture application starts");
        let factory = Arc::new(crate::test_stop_factory::RecordingStopFactory::refusing(
            "boom",
        ));
        locator.register_actor_factory(factory.clone()).await;

        let failed = app.cleanup_for_undeploy().await.unwrap_err();

        let ApplicationError::ShutdownFailed(text) = failed else {
            panic!("expected ShutdownFailed, got {failed:?}");
        };
        assert!(text.contains("had 2 failed step(s)"), "{text}");
        assert_eq!(text.matches(": boom").count(), 2, "{text}");
        assert_eq!(
            factory.stopped().len(),
            2,
            "a failed stop does not end the cleanup"
        );
    }

    #[tokio::test]
    async fn a_built_child_carries_no_facets_the_supervisor_attaches_them() {
        let locator: Arc<dyn plexspaces_actor::ServiceLocator> = fixture_locator().await;
        let actor = plexspaces_actor::ActorBuilder::from_spec(
            Box::new(plexspaces_actor::behavior::MockBehavior::new()),
            &plexspaces_proto::actor::v1::ActorSpawnSpec {
                identity: Some(plexspaces_proto::common::v1::ActorIdentity {
                    name: "w".into(),
                    actor_type: "Worker".into(),
                }),
                namespace: "facet-app".into(),
                tenant_id: "t".into(),
                ..Default::default()
            },
        )
        .build(locator.clone(), "test-node")
        .await
        .unwrap();
        let mut declared = fixture_child("w", "Worker");
        declared.facets = vec![plexspaces_test_utils::actors::proto_facet(
            "virtual_actor",
            &[("activation_strategy", "lazy")],
        )];
        let identity = declared.actor_identity.clone().unwrap();

        WasmApplication::announce_child_actor(
            &actor,
            &locator,
            &declared,
            &identity,
            ("facet-app", "t"),
            "hash",
        )
        .await;

        assert!(
            actor.list_facets().await.is_empty(),
            "the supervisor attaches declared facets"
        );
    }

    #[tokio::test]
    async fn a_simple_worker_is_spawned_tracked_and_stopped() {
        let locator = fixture_locator().await;
        let node: Arc<dyn ApplicationNode> = Arc::new(LocatorNode(locator));
        let mut app = fixture_app("simple-worker", None).await;
        *app.node.write().await = Some(node.clone());

        let ids = app
            .spawn_simple_worker(node)
            .await
            .expect("the worker is spawned");

        assert_eq!(ids.len(), 1);
        assert_eq!(*app.spawned_actor_ids.read().await, ids);
        app.stop(STOP_LIMIT).await.expect("stop");
    }

    fn reply_context() -> plexspaces_actor::ActorContext {
        plexspaces_actor::ActorContext::new(
            "test-node".to_string(),
            "t".to_string(),
            "reply-app".to_string(),
            Arc::new(plexspaces_actor::TestServiceLocatorStub::new())
                as Arc<dyn plexspaces_actor::ServiceLocator>,
            None,
        )
    }

    #[test]
    fn replies_are_sent_from_the_canonical_receiver_of_the_message() {
        let receiver = ActorId::new("w", "Worker", "reply-app", "test-node").unwrap();
        let message = Message {
            receiver_id: receiver.to_string(),
            ..Default::default()
        };

        assert_eq!(
            reply_actor_id(&reply_context(), &message).unwrap(),
            receiver
        );
    }

    #[test]
    fn a_reply_without_a_canonical_receiver_is_a_processing_error() {
        let message = Message {
            receiver_id: "not-canonical".to_string(),
            ..Default::default()
        };

        let refused = reply_actor_id(&reply_context(), &message).unwrap_err();

        assert!(
            matches!(&refused, BehaviorError::ProcessingError(text)
                if text.contains("reply path requires canonical receiver actor id")),
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn an_error_reply_to_a_tell_or_an_unresolvable_actor_is_dropped_quietly() {
        let tell = Message {
            receiver_id: "not-canonical".to_string(),
            ..Default::default()
        };
        let ask = Message {
            sender_id: "asker".to_string(),
            correlation_id: "c".to_string(),
            receiver_id: "not-canonical".to_string(),
            ..Default::default()
        };

        send_error_reply(&reply_context(), &tell, &"boom").await;
        send_error_reply(&reply_context(), &ask, &"boom").await;
    }
}
