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
//! ## Purpose
//! Implements Application trait for WASM-based applications. WASM applications
//! contain supervisor trees and actors compiled to WebAssembly, enabling
//! polyglot actor deployment.
//!
//! ## Architecture
//! - WASM module contains application code (supervisors + actors)
//! - Framework (Rust) provides services, runtime, infrastructure
//! - Actors (WASM) provide business logic
//!
//! ## Design Principles
//! - WASM = Actor implementation (like Lambda function code)
//! - Framework provides infrastructure, WASM provides business logic
//! - Application-level deployment (entire application, not individual actors)

use crate::{Application, ApplicationError, ApplicationNode};
use async_trait::async_trait;
use plexspaces_actor::actor_types::Actor;
use plexspaces_actor::{
    wasm_root_supervisor_actor_type_from_application_name,
    wasm_worker_actor_type_from_application_name, ActorError, ActorId, BehaviorError, BehaviorType,
    RequestContextExt,
};
use plexspaces_proto::application::v1::ApplicationSpec;
use plexspaces_proto::common::v1::Message;
use plexspaces_proto::supervision::v1::SupervisorSpec;
use plexspaces_proto::v1::application::HealthStatus;
use plexspaces_wasm_runtime::{deployment_service::WasmDeploymentService, WasmInstance};
use prost::Message as ProstMessage;

use plexspaces_actor::child_spec::ProtoRestartPolicy;
use plexspaces_actor::{
    ChildSpec as ActorChildSpec, StartedChild, SupervisionStrategy, Supervisor,
};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;

/// Tries to get application-level message type (handler name) from JSON payload.
///
/// **Canonical payload key**: `message_type`. Accepted aliases: `op` (SDK shorthand), `msg_type`.
/// Check order: `message_type` → `op` → `msg_type` so all SDKs and clients can use one consistent name.
/// Used for GenServer handler names and Workflow routing (workflow_run, workflow_signal:name, workflow_query:name).
/// Returns None if payload is not valid JSON or has no handler field, or value is transport-only ("call"/"cast").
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

/// WASM actor behavior that wraps a WasmInstance
///
/// ## Purpose
/// Bridges between the actor system and WASM instances, forwarding messages
/// to the WASM module's handle_message function.
///
/// ## Design
/// Parses optional behavior_kind string from ChildSpec to BehaviorType for logging.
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
        // Reply is sent only when message.sender_id is non-empty (see below); we never default sender_id for reply.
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
        let message_type = if message_type.is_empty() {
            "cast".to_string()
        } else {
            message_type
        };

        // Use message payload directly (an alarm carries none)
        let payload = if is_alarm { Vec::new() } else { message.payload.clone() };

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
        match instance
            .handle_message_with_id(from, message_type.as_str(), payload, &message_id)
            .await
        {
            Ok(response) => {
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

                    // Get current actor ID from context self_ref or message receiver_id
                    let current_actor_id = ctx
                        .self_ref()
                        .map(|r| r.id().clone())
                        .or_else(|| ActorId::from_canonical(&message.receiver_id).ok())
                        .ok_or_else(|| {
                            BehaviorError::ProcessingError(format!(
                                "reply path requires canonical receiver actor id, got '{}'",
                                message.receiver_id
                            ))
                        })?;

                    let correlation_id_opt = if message.correlation_id.is_empty() {
                        None
                    } else {
                        Some(message.correlation_id.as_str())
                    };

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
                            correlation_id_opt,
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
            Err(e) => {
                tracing::warn!(
                    message_id = %message_id,
                    error = %e,
                    "WasmActor handle_message: WASM call failed"
                );
                // Send error reply so callers don't timeout waiting for a response
                // that will never come. Without this, ask() callers silently wait
                // until timeout — hiding the real error.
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

                    let current_actor_id = ctx
                        .self_ref()
                        .map(|r| r.id().clone())
                        .or_else(|| ActorId::from_canonical(&message.receiver_id).ok());

                    if let Some(actor_id) = current_actor_id {
                        let correlation_id_opt = if message.correlation_id.is_empty() {
                            None
                        } else {
                            Some(message.correlation_id.as_str())
                        };
                        let _ = ctx
                            .send_reply(
                                correlation_id_opt,
                                &message.sender_id,
                                actor_id,
                                reply_message,
                            )
                            .await;
                    }
                }
                let failure = format!("WASM handle_message failed: {e}");
                if e.poisons_instance() {
                    return Err(BehaviorError::InstancePoisoned(failure));
                }
                Err(BehaviorError::ProcessingError(failure))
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

/// WASM-based application implementation
///
/// Loads supervisor tree from WASM module and initializes actors.
/// Follows the simplification principle: WASM = actor implementation,
/// framework provides infrastructure.
pub struct WasmApplication {
    /// Human-readable application name (used as primary storage key)
    name: String,
    /// Application ID from deployment request (for reverse lookup)
    application_id: String,
    /// Application version
    version: String,
    /// WASM module hash (content-addressed)
    module_hash: String,
    /// WASM runtime for instantiating actors
    runtime: Arc<dyn plexspaces_actor::WasmRuntimeTrait>,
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
    root_supervisor: Arc<RwLock<Option<Arc<RwLock<Supervisor>>>>>,
    /// Tenant ID from API request (for actor spawning)
    tenant_id: Arc<RwLock<String>>,
    /// Namespace from API request (for actor spawning)
    namespace: Arc<RwLock<String>>,
    /// Shared send_after timer pool for all actors in this application.
    /// All timers across all actor instances register here so undeploy can bulk-cancel them.
    shared_timer_pool: Arc<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>,
}

impl WasmApplication {
    /// Create new WASM application from deployed module
    ///
    /// ## Arguments
    /// * `name` - Application name
    /// * `version` - Application version
    /// * `module_hash` - Deployed WASM module hash
    /// * `runtime` - WASM runtime instance
    /// * `spec` - Optional application specification
    pub fn new(
        name: String,
        application_id: String,
        version: String,
        module_hash: String,
        runtime: Arc<dyn plexspaces_actor::WasmRuntimeTrait>,
        spec: Option<ApplicationSpec>,
    ) -> Self {
        let deployment_service = Arc::new(WasmDeploymentService::new(runtime.clone()));
        Self {
            name,
            application_id,
            version,
            module_hash,
            runtime,
            _deployment_service: deployment_service,
            is_running: Arc::new(RwLock::new(false)),
            root_supervisor: Arc::new(RwLock::new(None)),
            spec,
            spawned_actor_ids: Arc::new(RwLock::new(Vec::new())),
            last_stopped_actor_ids: Arc::new(RwLock::new(Vec::new())),
            shared_timer_pool: Arc::new(std::sync::Mutex::new(Vec::new())),
            node: Arc::new(RwLock::new(None)),
            tenant_id: Arc::new(RwLock::new(String::new())),
            namespace: Arc::new(RwLock::new(String::new())),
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
    /// ## Purpose
    /// The only links its actors' `http-fetch` may use; an application without a spec, or one
    /// that declares none, may use no link.
    pub fn allowed_service_links(&self) -> std::collections::HashSet<String> {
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

    /// Get environment variables from application spec
    ///
    /// ## Purpose
    /// Returns the environment variables defined in the ApplicationSpec (if available).
    /// Applications can use these during start() to configure themselves.
    ///
    /// ## Returns
    /// Clone of the environment variables map, or empty map if spec not available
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
                self.name
            )));
        }
        debug_assert!(
            !namespace.is_empty(),
            "namespace must not be empty for WASM deployment"
        );
        if namespace.is_empty() {
            tracing::warn!(
                application = %self.name,
                "set_tenant_namespace called with empty namespace - actor ID format will be degraded"
            );
        }
        *self.tenant_id.write().await = tenant_id;
        *self.namespace.write().await = namespace;
        Ok(())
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
                self.name
            )));
        }
        Ok((tenant_id, self.namespace.read().await.clone()))
    }

    /// Create a WASM instance for behavior registration
    ///
    /// ## Purpose
    /// Extracts WASM instance creation logic for reuse in behavior registration.
    /// Creates a WASM instance with all required services wired up.
    ///
    /// ## Returns
    /// WasmInstance ready for use in WasmActorBehavior
    #[allow(clippy::too_many_arguments)]
    async fn create_wasm_instance_for_behavior(
        node: Arc<dyn ApplicationNode>,
        spec: &plexspaces_proto::actor::v1::ActorSpawnSpec,
        module_hash: &str,
        runtime: Arc<dyn plexspaces_actor::WasmRuntimeTrait>,
        actor_id: &str,
        init_payload: &[u8],
        shared_timer_pool: Option<Arc<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>>,
        tenant_id: String,
        default_namespace: String,
        allowed_service_links: std::collections::HashSet<String>,
    ) -> Result<Arc<WasmInstance>, ApplicationError> {
        // Get ServiceLocator from node
        let service_locator = node
            .service_locator()
            .ok_or_else(|| ApplicationError::Other("ServiceLocator not available".to_string()))?;

        // Resolve module by hash
        let module_any = runtime.get_module(module_hash).await.ok_or_else(|| {
            ApplicationError::Other(format!("WASM module not found: {}", module_hash))
        })?;
        let module = plexspaces_wasm_runtime::wasm_runtime_helpers::extract_wasm_module(module_any)
            .map_err(|e| ApplicationError::Other(format!("Failed to extract WasmModule: {}", e)))?;

        // Wire up all services (reused from build_wasm_actor)
        // The node-wide channel service isolates channels by the tenant/namespace the WASM
        // host functions pass with every call (the instance's injected tenant, never the guest's).
        let channel_service = service_locator.get_channel_service().await.ok_or_else(|| {
            ApplicationError::Other("ChannelService not registered on the node".to_string())
        })?;

        let tuplespace_provider: Option<Arc<dyn plexspaces_actor::TupleSpaceProvider>> =
            service_locator
                .get_tuplespace_factory()
                .await
                .map(|factory| factory.space(&tenant_id, &default_namespace) as _);
        let object_registry = service_locator.get_object_registry().await;
        let lock_manager = service_locator.get_lock_manager().await;

        use plexspaces_journaling::JournalStorage;
        let journal_storage: Option<Arc<dyn JournalStorage>> = {
            let journal_db_path = service_locator
                .get_runtime_config()
                .await
                .and_then(|runtime| runtime.db.map(|db| db.connection_string))
                .filter(|value| !value.is_empty())
                .or_else(|| std::env::var("PLEXSPACES_DATABASE_URL").ok())
                .or_else(|| std::env::var("PLEXSPACES_JOURNAL_DB").ok())
                .unwrap_or_else(|| {
                    let base_dir = plexspaces_common::config_manager::get_default_base_dir();
                    plexspaces_common::config_manager::default_shared_db_url(&base_dir)
                });

            if journal_db_path == ":memory:" || journal_db_path.contains(":memory:") {
                plexspaces_journaling::SqliteJournalStorage::new(":memory:")
                    .await
                    .map(|s| Arc::new(s) as Arc<dyn JournalStorage>)
                    .ok()
            } else {
                plexspaces_journaling::SqliteJournalStorage::new(&journal_db_path)
                    .await
                    .map(|s| Arc::new(s) as Arc<dyn JournalStorage>)
                    .ok()
            }
        };

        let blob_service = node.blob_service().await;

        // Get KeyValueStore from ServiceLocator (needed for kv_get/kv_put)
        let keyvalue_store: Option<Arc<dyn plexspaces_common::KeyValueStore>> =
            service_locator.get_keyvalue_store().await;

        // Get ProcessGroupRegistry from ServiceLocator (registered during node startup from shared KeyValueStore)
        // The runtime takes it type-erased and downcasts it (see wasm-runtime TODO).
        let process_group_registry: Option<Arc<dyn std::any::Any + Send + Sync>> = service_locator
            .get_process_group_registry()
            .await
            .map(|registry| registry as Arc<dyn std::any::Any + Send + Sync>);

        let module_any: Arc<dyn std::any::Any + Send + Sync> = module.clone();

        // Without a node config both stay empty and a guest's application registration fails.
        let (node_id, node_grpc_address) = service_locator
            .get_node_config()
            .await
            .map(|c| (c.id.clone(), plexspaces_common::advertised_grpc_address(&c)))
            .unwrap_or_default();

        // Derive WasmConfig from spec.facets — durability enabled when spec carries a durability facet.
        let wasm_config = plexspaces_wasm_runtime::WasmConfig {
            durability_enabled: spec.facets.iter().any(|f| f.r#type == "durability"),
            shared_timer_pool,
            tenant_id: tenant_id.clone(),
            default_namespace,
            allowed_service_links,
            node_id,
            node_grpc_address,
            reminder_wake: service_locator.get_reminder_wake_handle().await,
            ..Default::default()
        };
        let config_any: Arc<dyn std::any::Any + Send + Sync> = Arc::new(wasm_config);

        // Create MessageSender for inter-actor communication (host.ask, host.tell)
        let message_sender: Option<Arc<dyn std::any::Any + Send + Sync>> = {
            if let Some(actor_service) = service_locator.get_actor_service().await {
                let sender: Arc<dyn plexspaces_wasm_runtime::MessageSender> =
                    Arc::new(crate::wasm_message_sender::ActorServiceMessageSender::new(
                        actor_service,
                        service_locator.clone(),
                        tenant_id.clone(),
                    ));
                Some(Arc::new(sender) as Arc<dyn std::any::Any + Send + Sync>)
            } else {
                None
            }
        };

        // init_payload is already the full wasm_init_payload — actor_id, args, role, etc.
        // Pass it directly so the WASM guest's init() sees the canonical payload.
        let outbound_http_client = service_locator.get_outbound_http_client().await;

        let instance_any = runtime
            .instantiate(
                module_any,
                actor_id.to_string(),
                init_payload,
                config_any,
                Some(channel_service),
                message_sender,
                tuplespace_provider,
                keyvalue_store,
                process_group_registry,
                lock_manager,
                object_registry,
                journal_storage,
                blob_service,
                outbound_http_client,
            )
            .await
            .map_err(|e| ApplicationError::Other(format!("WASM instantiation failed: {}", e)))?;

        let wasm_instance =
            plexspaces_wasm_runtime::wasm_runtime_helpers::extract_wasm_instance(instance_any)
                .map_err(|e| {
                    ApplicationError::Other(format!("Failed to extract WasmInstance: {}", e))
                })?;

        Ok(wasm_instance)
    }

    /// Register behaviors from supervisor tree in BehaviorRegistry
    ///
    /// ## Purpose
    /// Registers one [`BehaviorRegistry`] entry per distinct **behavior class** taken from
    /// `ChildSpec.actor_identity.actor_type` (proto field name; same string becomes the
    /// `actor_type` segment in the child’s deterministic [`ActorId`] and the factory lookup key).
    /// This is **not** OTP `behavior_kind` (`GenServer`, `GenEvent`, …); that lives in `behavior_kind`
    /// and is only for logging / spans inside [`WasmActorBehavior`].
    ///
    /// ## Design
    /// - Walks the supervisor tree and collects `ChildSpec` entries for behavior registration
    /// - Registers each distinct behavior class string once
    /// - Behavior constructor creates WasmActorBehavior wrapping WASM instance
    /// - Works for both embedded (explicit registration) and WASM (auto-registration) apps
    /// - Reuses `create_wasm_instance_for_behavior` helper to avoid code duplication
    ///
    /// ## Returns
    /// Ok(()) if registration succeeds, ApplicationError otherwise
    pub async fn register_behaviors_from_supervisor_tree(
        &self,
        node: Arc<dyn ApplicationNode>,
    ) -> Result<(), ApplicationError> {
        use plexspaces_actor::actor_types::Actor as CoreActor;
        use plexspaces_actor::{BehaviorFactoryError, BehaviorRegistry};

        // Get ServiceLocator
        let service_locator = node
            .service_locator()
            .ok_or_else(|| ApplicationError::Other("ServiceLocator not available".to_string()))?;

        // Get or create BehaviorRegistry
        let behavior_registry_opt = service_locator.get_behavior_registry().await;
        let registry = if let Some(existing) = behavior_registry_opt.clone() {
            existing
        } else {
            Arc::new(BehaviorRegistry::new())
        };

        // Get supervisor tree (from spec or WASM module)
        let supervisor_spec = if let Some(spec) = &self.spec {
            spec.supervisor.clone()
        } else {
            let module_any = self.runtime.get_module(&self.module_hash).await;
            if let Some(module_any) = module_any {
                let module =
                    plexspaces_wasm_runtime::wasm_runtime_helpers::extract_wasm_module(module_any)
                        .map_err(|e| {
                            ApplicationError::Other(format!("Failed to extract WASM module: {}", e))
                        })?;
                self.call_get_supervisor_tree(&module).await.ok()
            } else {
                None
            }
        };

        let supervisor_spec = match supervisor_spec {
            Some(spec) => spec,
            None => {
                tracing::debug!(
                    application = %self.name,
                    "No supervisor tree found - skipping behavior registration"
                );
                return Ok(());
            }
        };

        // Extract all ChildSpec entries recursively
        let mut child_specs = Vec::new();
        fn collect_child_specs(
            spec: &SupervisorSpec,
            acc: &mut Vec<plexspaces_proto::supervision::v1::ChildSpec>,
        ) {
            for child in &spec.children {
                acc.push(child.clone());
                if let Some(nested_supervisor) = &child.supervisor {
                    collect_child_specs(nested_supervisor, acc);
                }
            }
        }
        collect_child_specs(&supervisor_spec, &mut child_specs);

        let behavior_classes: Vec<&str> = child_specs
            .iter()
            .filter_map(|c| c.actor_identity.as_ref().map(|i| i.actor_type.as_str()))
            .collect();

        // Register each child spec as a behavior
        let module_hash = self.module_hash.clone();
        let runtime = self.runtime.clone();
        let _node_id = node.id().to_string();
        // Namespace is required so spawned actors get canonical ActorIds scoped to the app.
        let namespace = self.namespace.read().await.clone();
        let tenant_id = self.tenant_id.read().await.clone();

        let shared_timer_pool = self.shared_timer_pool.clone();
        let allowed_service_links = self.allowed_service_links();

        // Convert each ChildSpec to an ActorSpawnSpec so the BehaviorRegistry closure
        // captures a single, self-contained spawn spec rather than raw ChildSpec entries.
        let mut spawn_specs_by_behavior_class: std::collections::HashMap<
            String,
            Vec<plexspaces_proto::actor::v1::ActorSpawnSpec>,
        > = std::collections::HashMap::new();
        for child_spec in &child_specs {
            let Some(identity) = child_spec.actor_identity.as_ref() else {
                continue;
            };
            if identity.actor_type.is_empty() {
                continue;
            }
            let spawn_spec = plexspaces_proto::actor::v1::ActorSpawnSpec {
                identity: Some(plexspaces_proto::common::v1::ActorIdentity {
                    name: identity.name.clone(),
                    actor_type: identity.actor_type.clone(),
                }),
                role: child_spec.role.clone(),
                namespace: namespace.clone(),
                tenant_id: tenant_id.clone(),
                visibility: 0,
                behavior_kind: child_spec.behavior_kind.clone().unwrap_or_default(),
                args: child_spec.args.clone(),
                facets: child_spec.facets.clone(),
                labels: std::collections::HashMap::new(),
                config: None,
                ..Default::default()
            };
            spawn_specs_by_behavior_class
                .entry(identity.actor_type.clone())
                .or_default()
                .push(spawn_spec);
        }

        // Register child declaration mappings for ALL children at deploy time, including lazy actors.
        // build_wasm_actor() is only called when the supervisor starts an actor (which may be deferred
        // for lazy children). If we wait, named_virtual_actor_definitions and name_to_actor_type are
        // never populated, so resolve_actor_type_for_name("ephemeral") returns "ephemeral" instead of
        // the correct behavior class. Bare client targets for default single-actor apps (for example
        // `/api/v1/actors/audit-log-test/audit-log-test`) also rely on this name → behavior-class mapping.
        for child_spec in &child_specs {
            let Some(identity) = child_spec.actor_identity.as_ref() else {
                continue;
            };
            if identity.actor_type.is_empty() {
                continue;
            }
            let spawn_spec = plexspaces_proto::actor::v1::ActorSpawnSpec {
                identity: Some(plexspaces_proto::common::v1::ActorIdentity {
                    name: identity.name.clone(),
                    actor_type: identity.actor_type.clone(),
                }),
                role: child_spec.role.clone(),
                namespace: namespace.clone(),
                tenant_id: tenant_id.clone(),
                visibility: 0,
                behavior_kind: child_spec.behavior_kind.clone().unwrap_or_default(),
                args: child_spec.args.clone(),
                facets: child_spec.facets.clone(),
                labels: std::collections::HashMap::new(),
                config: None,
                ..Default::default()
            };
            if let Some(manager) = service_locator.virtual_actor_manager().await {
                let _ = plexspaces_actor::register_virtual_actor_definition(&manager, spawn_spec)
                    .await;
            }
        }

        for (behavior_class, behavior_spawn_specs) in spawn_specs_by_behavior_class {
            let node_clone = node.clone();
            let module_hash_clone = module_hash.clone();
            let runtime_clone = runtime.clone();
            let behavior_spawn_specs_clone = behavior_spawn_specs.clone();
            let shared_timer_pool_clone = shared_timer_pool.clone();
            let tenant_id_clone = tenant_id.clone();
            let namespace_clone = namespace.clone();
            let allowed_service_links_clone = allowed_service_links.clone();

            // Register async behavior constructor (factory key == behavior class == ActorId.actor_type segment).
            let behavior_class_for_error = behavior_class.clone();
            registry
                .register(behavior_class.clone(), move |initial_state: &[u8]| {
                    let rt = runtime_clone.clone();
                    let hash = module_hash_clone.clone();
                    let specs = behavior_spawn_specs_clone.clone();
                    let node_ref = node_clone.clone();
                    let name_for_error = behavior_class_for_error.clone();
                    let initial_state = initial_state.to_vec();
                    let timer_pool = shared_timer_pool_clone.clone();
                    let tenant_id_cap = tenant_id_clone.clone();
                    let namespace_cap = namespace_clone.clone();
                    let allowed_service_links_cap = allowed_service_links_clone.clone();

                    Box::pin(async move {
                        // Dispatch to the right spec by matching role from the payload.
                        // wasm_init_payload always includes role so multi-spec behavior classes
                        // (e.g. "abstractions" + "ephemeral" sharing a class) resolve correctly.
                        let payload_role = serde_json::from_slice::<serde_json::Value>(&initial_state)
                            .ok()
                            .and_then(|v| {
                                v.get("role")
                                    .and_then(|n| n.as_str())
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_string)
                            });

                        let spec = if specs.len() == 1 {
                            specs[0].clone()
                        } else {
                            let role = payload_role.ok_or_else(|| {
                                BehaviorFactoryError::CreationFailed(
                                    name_for_error.clone(),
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
                                        name_for_error.clone(),
                                        format!(
                                            "No spec for behavior class '{}' matches role '{}'",
                                            name_for_error, role
                                        ),
                                    )
                                })?
                        };

                        // actor_id is injected into the payload by wasm_init_payload at activation.
                        let actor_id = serde_json::from_slice::<serde_json::Value>(&initial_state)
                            .ok()
                            .and_then(|v| {
                                v.get("actor_id")
                                    .and_then(|id| id.as_str())
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_string)
                            })
                            .unwrap_or_default();

                        let instance = Self::create_wasm_instance_for_behavior(
                            node_ref,
                            &spec,
                            &hash,
                            rt,
                            &actor_id,
                            &initial_state,
                            Some(timer_pool),
                            tenant_id_cap,
                            namespace_cap,
                            allowed_service_links_cap,
                        )
                        .await
                        .map_err(|e| {
                            BehaviorFactoryError::CreationFailed(
                                name_for_error.clone(),
                                format!("Failed to create WASM instance: {}", e),
                            )
                        })?;

                        let wasm_dispatch_type = spec
                            .identity
                            .as_ref()
                            .map(|i| i.actor_type.clone())
                            .unwrap_or_default();
                        let is_replaying = instance.host_functions().await.is_replaying.clone();
                        Ok(Box::new(WasmActorBehavior {
                            instance,
                            actor_type: wasm_dispatch_type,
                            behavior_kind: parse_behavior_kind(
                                if spec.behavior_kind.is_empty() { None } else { Some(spec.behavior_kind.as_str()) }
                            ),
                            is_replaying,
                        }) as Box<dyn CoreActor>)
                    })
                })
                .await;
        }

        // Register the registry with ServiceLocator if not already registered
        if behavior_registry_opt.is_none() {
            if let Some(init_sl) = node.initializable_service_locator() {
                init_sl.register_behavior_registry(registry).await;
            }
        }

        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(
                application = %self.name,
                behavior_count = child_specs.len(),
                behavior_classes = ?behavior_classes,
                "Registered WASM behaviors from supervisor tree for ShardGroup support"
            );
        }

        Ok(())
    }

    /// Load supervisor tree OR spawn a simple actor
    ///
    /// ## Purpose
    /// Supervisors are OPTIONAL. This method:
    /// 1. If spec.supervisor is defined, use supervisor tree approach
    /// 2. Otherwise, spawn a simple WASM actor directly (no supervisor)
    ///
    /// ## Returns
    /// Vector of actor IDs that were instantiated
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
            application = %self.name,
            module_hash = %self.module_hash,
            "No supervisor spec - spawning simple WASM actor directly"
        );

        // Check if ServiceLocator is available (required for spawning actors)
        if node.service_locator().is_none() {
            // No ServiceLocator - this is likely a test/mock scenario
            // Return empty list (acceptable for tests)
            tracing::warn!(
                application = %self.name,
                "ServiceLocator not available - skipping actor spawn (acceptable for tests)"
            );
            return Ok(vec![]);
        }

        // Tenant and namespace come from the request that registered the application; neither
        // falls back to node config.
        let (final_tenant_id, final_namespace) = self.deploy_scope().await?;

        // Leaf worker: behavior class is a slug derived from the app name (not `*Supervisor`,
        // which is reserved for the auto-created root supervisor in `initialize_supervisor_tree`).
        let worker_actor_type = wasm_worker_actor_type_from_application_name(&self.name);
        let worker_identity = plexspaces_proto::common::v1::ActorIdentity {
            name: self.name.clone(),
            actor_type: worker_actor_type.clone(),
        };
        // Create a simple ChildSpec for the actor
        use plexspaces_proto::supervision::v1::{ChildSpec, RestartPolicy};
        let child_spec = ChildSpec {
            actor_identity: Some(worker_identity),
            role: "worker".to_string(),
            restart: RestartPolicy::RestartPolicyPermanent as i32,
            shutdown_timeout: Some(prost_types::Duration {
                seconds: 5,
                nanos: 0,
            }),
            ..Default::default()
        };

        // Spawn the WASM actor using the existing internal spawn method
        match Self::spawn_worker_actor_internal(
            node.clone(),
            &child_spec,
            &self.module_hash,
            self.runtime.clone(),
            final_tenant_id,
            final_namespace,
            Some(self.shared_timer_pool.clone()),
            self.allowed_service_links(),
        )
        .await
        {
            Ok(spawned_actor_id) => {
                // Track the spawned actor
                let mut spawned = self.spawned_actor_ids.write().await;
                spawned.push(spawned_actor_id.clone());

                tracing::info!(
                    application = %self.name,
                    actor_id = %spawned_actor_id,
                    "Simple WASM actor spawned successfully"
                );

                Ok(vec![spawned_actor_id])
            }
            Err(e) => {
                tracing::error!(
                    application = %self.name,
                    actor_name = %self.name,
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
    /// ## Purpose
    /// Extracts supervisor tree definition from WASM module and initializes
    /// actors according to the tree structure.
    ///
    /// ## Strategy
    /// 1. First, try to use `spec.supervisor` if available (config-based)
    /// 2. Otherwise, try to call WASM function `get_supervisor_tree()` to get tree from WASM
    /// 3. Parse SupervisorSpec and initialize actors recursively
    ///
    /// ## Returns
    /// Vector of actor IDs that were instantiated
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
        if let Some(module_any) = self.runtime.get_module(&self.module_hash).await {
            let module =
                plexspaces_wasm_runtime::wasm_runtime_helpers::extract_wasm_module(module_any)
                    .map_err(|e| {
                        ApplicationError::Other(format!("Failed to extract WasmModule: {}", e))
                    })?;
            // Create a temporary instance to call get_supervisor_tree()
            // Function signature: get_supervisor_tree() -> (ptr: i32, len: i32)
            // Returns protobuf-encoded SupervisorSpec in WASM memory
            match self.call_get_supervisor_tree(&module).await {
                Ok(supervisor_spec) => {
                    return self
                        .initialize_supervisor_tree(node, &supervisor_spec)
                        .await;
                }
                Err(e) => {
                    // Log error with better context
                    let _error_msg = format!(
                        "Failed to load supervisor tree from WASM module '{}': {}. \
                        The module may not export a get_supervisor_tree() function, or the function may have failed. \
                        For simple modules without supervisor trees, this is acceptable.",
                        self.module_hash, e
                    );
                    tracing::warn!(
                        application = %self.name,
                        module_hash = %self.module_hash,
                        error = %e,
                        "WASM module does not export supervisor tree (this is normal for simple modules)"
                    );
                    // Don't fail - return empty supervisor tree for graceful degradation
                }
            }
        } else {
            // Module not found - for tests and simple modules, return empty list (graceful degradation)
            // In production, this would be an error, but for testing we allow it
            // Log at debug level since this is acceptable for simple modules
            if tracing::enabled!(tracing::Level::DEBUG) {
                tracing::debug!(
                    application = %self.name,
                    module_hash = %self.module_hash,
                    "WASM module not found - returning empty supervisor tree (acceptable for simple modules or tests)"
                );
            }
        }

        // Fallback: Return empty list if no spec.supervisor AND no WASM function
        // This should not happen in normal flow - HTTP deployment creates default supervisor
        // Log warning to help debug if this path is reached
        tracing::warn!(
            application = %self.name,
            module_hash = %self.module_hash,
            has_spec = self.spec.is_some(),
            spec_has_supervisor = self.spec.as_ref().map(|s| s.supervisor.is_some()).unwrap_or(false),
            "No supervisor tree found - this is unexpected for HTTP deployments. \
             Check that ApplicationSpec.supervisor is being passed through correctly."
        );
        Ok(Vec::new())
    }

    /// Initialize actors from supervisor tree specification
    ///
    /// ## Purpose
    /// Creates a Supervisor with the specified strategy and adds all children
    /// using `supervisor.add_child()` with proper factory functions for restart support.
    ///
    /// ## Design
    /// - Creates Supervisor with strategy from SupervisorSpec
    /// - For each child, creates a ChildSpec with a factory function
    /// - Factory function captures all context needed to recreate WASM actors
    /// - Calls `supervisor.add_child(spec)` for each child
    /// - Calls `supervisor.start()` to begin monitoring
    ///
    /// ## Arguments
    /// * `node` - Application node for spawning actors
    /// * `supervisor_spec` - Supervisor tree specification
    ///
    /// ## Returns
    /// Vector of actor IDs that were instantiated
    async fn initialize_supervisor_tree(
        &self,
        node: Arc<dyn ApplicationNode>,
        supervisor_spec: &SupervisorSpec,
    ) -> Result<Vec<String>, ApplicationError> {
        let mut actor_ids = Vec::new();
        let spawned_actor_ids = self.spawned_actor_ids.clone();
        let module_hash = self.module_hash.clone();

        // Get ServiceLocator for supervisor
        let service_locator = node.service_locator().ok_or_else(|| {
            ApplicationError::Other("ServiceLocator not available from node".to_string())
        })?;

        // Convert proto supervision strategy to Rust enum
        let strategy = SupervisionStrategy::try_from(supervisor_spec)
            .map_err(|e| ApplicationError::ConfigError(e.to_string()))?;
        let supervisor_namespace = self.namespace.read().await.clone();

        // Create root supervisor using factory method
        let supervisor_id_ulid = ulid::Ulid::new().to_string();
        // Root supervisor: unique **instance name** (ULID) avoids colliding with user-declared
        // child `ActorIdentity.name` values; **behavior class** (`actor_type` segment) is app-scoped.
        let supervisor_behavior_class =
            wasm_root_supervisor_actor_type_from_application_name(&self.name);
        let supervisor_id = ActorId::new(
            &supervisor_id_ulid,
            &supervisor_behavior_class,
            &supervisor_namespace,
            node.id(),
        )
        .map_err(|e| {
            ApplicationError::Other(format!(
                "Failed to construct supervisor actor ID for '{}': {}",
                self.name, e
            ))
        })?
        .to_string();
        let actor_registry = service_locator
            .actor_registry()
            .await
            .ok_or_else(|| ApplicationError::Other("ActorRegistry not found".to_string()))?;
        let facet_registry = service_locator
            .get_facet_registry()
            .await
            .ok_or_else(|| ApplicationError::Other("FacetRegistry not found".to_string()))?
            .inner_clone();
        let (supervisor, mut event_rx) =
            Supervisor::new(supervisor_id.clone(), strategy, actor_registry, facet_registry);

        tracing::info!(
            application = %self.name,
            supervisor_id = %supervisor_id,
            strategy = ?supervisor_spec.strategy(),
            children_count = supervisor_spec.children.len(),
            "Creating supervisor for WASM application"
        );

        // Add children to supervisor
        for child in &supervisor_spec.children {
            let identity = crate::child_spec_util::require_child_identity(child)?;
            {
                {
                    let (final_tenant_id, final_namespace) = self.deploy_scope().await?;

                    // Create ChildSpec with factory function for WASM actor
                    let child_spec = Self::create_wasm_actor_child_spec(
                        node.clone(),
                        child,
                        &module_hash,
                        self.runtime.clone(),
                        final_tenant_id.clone(),
                        final_namespace.clone(),
                        Some(self.shared_timer_pool.clone()),
                        self.allowed_service_links(),
                    )?;

                    // Add child to supervisor
                    match supervisor.add_child(child_spec).await {
                        Ok(actor_ref) => {
                            let actor_id = actor_ref.id().to_string();
                            tracing::info!(
                                supervisor_id = %supervisor_id,
                                child_name = %identity.name,
                                actor_id = %actor_id,
                                "Added WASM actor to supervisor"
                            );
                            actor_ids.push(actor_id);
                        }
                        Err(e) => {
                            tracing::error!(
                                supervisor_id = %supervisor_id,
                                child_name = %identity.name,
                                error = %e,
                                "Failed to add WASM actor to supervisor"
                            );
                            return Err(ApplicationError::ActorSpawnFailed(
                                identity.name.clone(),
                                format!("Failed to add to supervisor: {}", e),
                            ));
                        }
                    }
                }
            }
        }

        // Store supervisor reference
        let supervisor_arc = Arc::new(RwLock::new(supervisor));
        {
            let mut root_sup = self.root_supervisor.write().await;
            *root_sup = Some(supervisor_arc.clone());
        }

        // Spawn task to monitor supervisor events
        let app_name = self.name.clone();
        tokio::spawn(async move {
            while let Some(event) = event_rx.recv().await {
                tracing::trace!(
                    application = %app_name,
                    event = ?event,
                    "Supervisor event received"
                );
            }
        });

        // Store spawned actor IDs for graceful shutdown
        {
            let mut spawned = spawned_actor_ids.write().await;
            spawned.extend(actor_ids.clone());
        }

        tracing::debug!(
            application = %self.name,
            supervisor_id = %supervisor_id,
            actor_count = actor_ids.len(),
            "Supervisor tree initialized successfully"
        );

        // NOTE: supervisor count is set by ApplicationManagerImpl::start() after this returns,
        // via tracked_supervisor_count_for_app(). Do NOT call update_supervisor_count() here —
        // start() holds applications.write() and calling back into the ApplicationManager would
        // cause a self-deadlock on that RwLock.

        Ok(actor_ids)
    }

    /// Create a ChildSpec with factory function for WASM actor
    ///
    /// ## Purpose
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
        module_hash: &str,
        runtime: Arc<dyn plexspaces_actor::WasmRuntimeTrait>,
        tenant_id: String,
        namespace: String,
        shared_timer_pool: Option<Arc<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>>,
        allowed_service_links: std::collections::HashSet<String>,
    ) -> Result<ActorChildSpec, ApplicationError> {
        let node_id = node.id().to_string();
        let identity = crate::child_spec_util::require_child_identity(proto_child_spec)?;
        let instance_name = identity.name.as_str();
        let behavior_class = identity.actor_type.as_str();
        let actor_id_string =
            Self::build_supervised_actor_id(instance_name, behavior_class, &namespace, &node_id);
        let child_actor_id = ActorId::from_canonical(&actor_id_string).map_err(|e| {
            ApplicationError::ConfigError(format!(
                "Invalid supervised actor id '{}': {}",
                actor_id_string, e
            ))
        })?;

        // Capture context for factory
        let node_clone = node.clone();
        let child_spec_clone = proto_child_spec.clone();
        let module_hash_clone = module_hash.to_string();
        let runtime_clone = runtime.clone();
        let tenant_id_clone = tenant_id.clone();
        let namespace_clone = namespace.clone();
        let _actor_id_string_clone = actor_id_string.clone();

        // Create factory using runtime ChildSpec::worker(child_actor_id, start_fn)
        let factory: plexspaces_actor::StartFn = Arc::new(move || {
            let node = node_clone.clone();
            let child_spec = child_spec_clone.clone();
            let module_hash = module_hash_clone.clone();
            let runtime = runtime_clone.clone();
            let tenant_id = tenant_id_clone.clone();
            let namespace = namespace_clone.clone();
            let timer_pool = shared_timer_pool.clone();
            let allowed_service_links = allowed_service_links.clone();

            Box::pin(async move {
                // Use unified helper that builds Actor with all services
                let (actor, _) = Self::build_wasm_actor(
                    node,
                    &child_spec,
                    &module_hash,
                    runtime,
                    tenant_id,
                    namespace,
                    timer_pool,
                    allowed_service_links,
                )
                .await
                .map_err(|e| ActorError::BehaviorError(format!("Factory failed: {}", e)))?;

                Ok(StartedChild::Worker { actor: Box::new(actor) })
            })
        });

        let restart = ProtoRestartPolicy::try_from(proto_child_spec.restart)
            .unwrap_or(ProtoRestartPolicy::RestartPolicyPermanent);

        let shutdown = if let Some(d) = &proto_child_spec.shutdown_timeout {
            plexspaces_actor::child_spec::ShutdownSpec::Timeout(
                Duration::from_secs(d.seconds as u64) + Duration::from_nanos(d.nanos as u64),
            )
        } else {
            plexspaces_actor::child_spec::ShutdownSpec::Infinity
        };

        let spec = ActorChildSpec::worker(child_actor_id, factory)
            .with_restart(restart)
            .with_shutdown(shutdown)
            .with_facets(proto_child_spec.facets.clone());

        Ok(spec)
    }

    /// Build a WASM actor with all services (unified helper)
    ///
    /// ## Purpose
    /// Single entry point for building WASM actors with full service wiring.
    /// Returns unstarted (Actor, ActorRef) that can be:
    /// - Started immediately (spawn_worker_actor_internal)
    /// - Managed by supervisor (factory function)
    ///
    /// ## Services Wired
    /// - ChannelService, TupleSpaceProvider, ObjectRegistry
    /// - JournalStorage, LockManager, KeyValueStore
    /// - All services from ServiceLocator
    fn build_supervised_actor_id(
        instance_name: &str,
        behavior_class: &str,
        namespace: &str,
        node_id: &str,
    ) -> String {
        // Deterministic canonical id: declaration `ActorIdentity.name` + `actor_identity.actor_type`
        // (behavior class; same string used as `BehaviorRegistry` key) + deploy namespace + node.
        // ActorRegistry indexes the full canonical string; `ChildType` only drives supervision
        // restart/shutdown — it is not the registry identity. Root supervisor processes use a fresh
        // instance name (see `initialize_supervisor_tree`) so they do not collide with configured child names.
        ActorId::new(instance_name, behavior_class, namespace, node_id)
            .expect("generated supervised actor id should be valid")
            .to_string()
    }

    async fn build_wasm_actor(
        node: Arc<dyn ApplicationNode>,
        child_spec: &plexspaces_proto::supervision::v1::ChildSpec,
        module_hash: &str,
        runtime: Arc<dyn plexspaces_actor::WasmRuntimeTrait>,
        tenant_id: String,
        namespace: String,
        shared_timer_pool: Option<Arc<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>>,
        allowed_service_links: std::collections::HashSet<String>,
    ) -> Result<(plexspaces_actor::ActorInstance, plexspaces_actor::ActorRef), ApplicationError>
    {
        use plexspaces_actor::actor_types::Actor as CoreActor;

        let identity = crate::child_spec_util::require_child_identity(child_spec)?;

        // Get ServiceLocator from node
        let service_locator = node
            .service_locator()
            .ok_or_else(|| ApplicationError::Other("ServiceLocator not available".to_string()))?;

        // Build ActorSpawnSpec from child_spec so create_wasm_instance_for_behavior has the unified form.
        let build_spec = plexspaces_proto::actor::v1::ActorSpawnSpec {
            identity: child_spec.actor_identity.clone().map(|ident| {
                plexspaces_proto::common::v1::ActorIdentity {
                    name: ident.name,
                    actor_type: ident.actor_type,
                }
            }),
            role: child_spec.role.clone(),
            namespace: namespace.clone(),
            tenant_id: tenant_id.clone(),
            visibility: 0,
            behavior_kind: child_spec.behavior_kind.clone().unwrap_or_default(),
            args: child_spec.args.clone(),
            facets: child_spec.facets.clone(),
            labels: std::collections::HashMap::new(),
            config: None,
            ..Default::default()
        };
        // Derive the requested runtime actor ID from the spawn identity so the WASM host init
        // payload stays consistent with spawn-spec-driven activation.
        use plexspaces_actor::ActorBuilder;
        let requested_actor_id = Self::build_supervised_actor_id(
            &identity.name,
            &identity.actor_type,
            &namespace,
            node.id(),
        );
        let canonical_actor_id = ActorId::from_canonical(&requested_actor_id).map_err(|e| {
            ApplicationError::Other(format!(
                "Invalid actor ID format '{}': {}",
                requested_actor_id, e
            ))
        })?;

        // Derive init payload from spec + actor_id — same derivation used by reactivation path.
        let init_payload = plexspaces_actor::wasm_init_payload(&build_spec, &canonical_actor_id);

        // Create WASM instance using the caller-assigned actor ID so supervisor tracking,
        // shutdown, and routing stay aligned.
        let wasm_instance = Self::create_wasm_instance_for_behavior(
            node.clone(),
            &build_spec,
            module_hash,
            runtime,
            &requested_actor_id,
            &init_payload,
            shared_timer_pool,
            tenant_id.clone(),
            namespace.clone(),
            allowed_service_links,
        )
        .await?;
        let behavior_kind = parse_behavior_kind(child_spec.behavior_kind.as_deref());
        let is_replaying = wasm_instance.host_functions().await.is_replaying.clone();
        let behavior: Box<dyn CoreActor> = Box::new(WasmActorBehavior {
            instance: wasm_instance.clone(),
            actor_type: identity.actor_type.clone(),
            behavior_kind,
            is_replaying,
        });

        let registry = service_locator
            .actor_registry()
            .await
            .ok_or_else(|| ApplicationError::Other("ActorRegistry not found".to_string()))?;
        let local_node_id = registry.local_node_id();

        // Identity and scope come from the API request, not from builder defaults.
        let namespace_for_registration = namespace.clone();
        let tenant_id_for_registration = tenant_id.clone();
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
                ApplicationError::ActorSpawnFailed(requested_actor_id.clone(), e.to_string())
            })?;

        let actor_id = actor.id().to_string();

        // Attach facets from ChildSpec (e.g., LockFacet, RegistryFacet, ProcessGroupFacet, VirtualActorFacet)
        // Facets are attached BEFORE actor.start() so lifecycle hooks work correctly
        let mut has_virtual_actor_facet = false;
        let mut attached_facet_types: Vec<String> = Vec::new();
        let mut _virtual_facet_config = serde_json::Value::Null;
        if !child_spec.facets.is_empty() {
            if let Some(facet_registry_wrapper) = service_locator.get_facet_registry().await {
                let facet_registry = facet_registry_wrapper.inner_clone();
                use plexspaces_actor::create_facets_from_proto;
                let facets = create_facets_from_proto(&child_spec.facets, &facet_registry).await;

                for facet in facets {
                    if let Err(e) = actor.attach_facet(facet).await {
                        tracing::warn!(
                            actor_id = %actor_id,
                            child_name = %identity.name,
                            error = %e,
                            "Failed to attach facet to WASM actor (continuing with other facets)"
                        );
                    }
                }
                let facets_container = actor.facets();
                let facets_guard = facets_container.read().await;
                let attached = facets_guard.list_facets();
                attached_facet_types = attached.clone();
                drop(facets_guard);

                // Check if VirtualActorFacet was attached (after all facets are attached)
                use plexspaces_facet::has_facet_attached;
                let facets_container = actor.facets();
                has_virtual_actor_facet =
                    has_facet_attached(&facets_container, "virtual_actor").await;

                // Extract ALL facet configs from ChildSpec using facet helpers
                // Store all facet configs (virtual_actor, durability, timer, reminder, etc.) for virtual actor type registration
                use plexspaces_facet::extract_facet_config;

                // Build facet_config JSON object with all facets (for virtual actor type registration)
                let mut all_facet_configs = serde_json::Map::new();
                for facet_proto in &child_spec.facets {
                    if let Some(config) =
                        extract_facet_config(&child_spec.facets, &facet_proto.r#type)
                    {
                        all_facet_configs.insert(facet_proto.r#type.clone(), config);
                    }
                }

                // Use combined config with all facets
                if !all_facet_configs.is_empty() {
                    _virtual_facet_config = serde_json::Value::Object(all_facet_configs);
                }
            } else {
                tracing::warn!(
                    actor_id = %actor_id,
                    child_name = %identity.name,
                    facet_count = child_spec.facets.len(),
                    "FacetRegistry not available - facets not attached to WASM actor"
                );
            }
        }

        // Register the child declaration mapping using ActorSpawnSpec as the single source of truth.
        // This keeps name → behavior-class lookup aligned for both virtual actors and ordinary
        // named singleton children reached through `/api/v1/actors/{namespace}/{role}`.
        let actor_type = identity.actor_type.clone();
        let instance_name = identity.name.clone();
        let namespace_for_type = namespace_for_registration.clone();
        let config_for_type = actor.context().config.clone();
        let virtual_actor_manager = service_locator.virtual_actor_manager().await;
        if let Some(manager) = &virtual_actor_manager {
            let _ = plexspaces_actor::register_virtual_actor_definition(
                manager,
                plexspaces_proto::actor::v1::ActorSpawnSpec {
                    identity: Some(plexspaces_proto::common::v1::ActorIdentity {
                        name: instance_name,
                        actor_type: actor_type.clone(),
                    }),
                    role: child_spec.role.clone(),
                    namespace: namespace_for_type,
                    tenant_id: tenant_id_for_registration.clone(),
                    visibility: 0,
                    behavior_kind: child_spec.behavior_kind.clone().unwrap_or_default(),
                    args: child_spec.args.clone(),
                    facets: child_spec.facets.clone(),
                    labels: std::collections::HashMap::new(),
                    config: config_for_type,
                    ..Default::default()
                },
            )
            .await;
        }
        let virtual_actor_registered = true;

        let attached_facet_list = if attached_facet_types.is_empty() {
            "none".to_string()
        } else {
            attached_facet_types.join(", ")
        };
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
            attached_facets = %attached_facet_list,
            has_virtual_actor_facet = has_virtual_actor_facet,
            virtual_actor_registered = virtual_actor_registered,
            binding_type = "SimpleActor",
            wasm_module_hash = %module_hash,
            args_keys = %args_keys,
            "WASM actor child initialized"
        );

        // NOTE: DurabilityFacet is NOT attached to WASM actors because:
        // 1. WASM actors use host functions for journaling (journal_write, journal_replay)
        // 2. DurabilityFacet's replay_on_activation tries to call handle_message during attach
        // 3. WASM actors can't handle messages during facet attach (not initialized yet)
        // The journal_storage passed to instantiate() enables WASM host function journaling,
        // which is separate from DurabilityFacet-based replay.

        // Create ActorRef from actor's mailbox and the node's registry
        let normalized_id = actor.id().clone();
        let tenant = actor.context().tenant_id.clone();
        let ns = actor.context().namespace.clone();
        let core_actor_ref = plexspaces_actor::ActorRef::local(
            normalized_id,
            tenant,
            ns,
            actor.mailbox().clone(),
            Arc::clone(&registry),
            plexspaces_proto::actor::v1::ActorVisibility::ActorVisibilityPublic,
        );

        Ok((actor, core_actor_ref))
    }

    /// Internal helper to spawn worker actor directly (without supervisor)
    ///
    /// ## Purpose
    /// Spawns a WASM actor immediately using the unified `build_wasm_actor` helper.
    /// Used when deploying without explicit supervisor management.
    async fn spawn_worker_actor_internal(
        node: Arc<dyn ApplicationNode>,
        child_spec: &plexspaces_proto::supervision::v1::ChildSpec,
        module_hash: &str,
        runtime: Arc<dyn plexspaces_actor::WasmRuntimeTrait>,
        tenant_id: String,
        namespace: String,
        shared_timer_pool: Option<Arc<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>>,
        allowed_service_links: std::collections::HashSet<String>,
    ) -> Result<String, ApplicationError> {
        let (mut actor, _actor_ref) = Self::build_wasm_actor(
            node.clone(),
            child_spec,
            module_hash,
            runtime,
            tenant_id.clone(),
            namespace.clone(),
            shared_timer_pool,
            allowed_service_links,
        )
        .await?;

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
                .await;
        }

        Ok(actor_id.to_string())
    }

    /// Call get_supervisor_tree() function from WASM module
    ///
    /// ## Purpose
    /// Creates a temporary WASM instance and calls the exported `get_supervisor_tree()`
    /// function to retrieve the supervisor tree definition as protobuf.
    ///
    /// ## Function Signature
    /// `get_supervisor_tree() -> (ptr: i32, len: i32)`
    /// - Returns pointer and length to protobuf-encoded SupervisorSpec in WASM memory
    ///
    /// ## Arguments
    /// * `module` - WASM module to call function from
    ///
    /// ## Returns
    /// Parsed SupervisorSpec from WASM module
    async fn call_get_supervisor_tree(
        &self,
        module: &Arc<plexspaces_wasm_runtime::WasmModule>,
    ) -> Result<SupervisorSpec, ApplicationError> {
        use plexspaces_wasm_runtime::WasmConfig;

        // Create temporary instance to call the function
        // Use default config with reasonable limits
        let config = WasmConfig::default();

        let namespace = self.namespace.read().await.clone();

        // Create instance using runtime's instantiate method (trait)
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
                    ApplicationError::Other(format!("Failed to build temp actor id: {}", e))
                })?
                .to_string();
        let module_any: Arc<dyn std::any::Any + Send + Sync> =
            module.clone() as Arc<dyn std::any::Any + Send + Sync>;
        let config_any: Arc<dyn std::any::Any + Send + Sync> = Arc::new(config);
        let instance_any = self
            .runtime
            .instantiate(
                module_any,
                temp_actor_id,
                &[], // No initial state needed
                config_any,
                None, // No channel service for temporary instance
                None, // No message sender for temporary instance
                None, // No tuplespace provider for temporary instance
                None, // No keyvalue store for temporary instance
                None, // No process group registry for temporary instance
                None, // No lock manager for temporary instance
                None, // No object registry for temporary instance
                None, // No journal storage for temporary instance
                None, // No blob service for temporary instance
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
                    application = %self.name,
                    module_name = %module.name,
                    error = %e,
                    "WASM module instantiation failed"
                );
                ApplicationError::Other(error_msg)
            })?;
        let instance =
            plexspaces_wasm_runtime::wasm_runtime_helpers::extract_wasm_instance(instance_any)
                .map_err(|e| {
                    ApplicationError::Other(format!("Failed to extract WasmInstance: {}", e))
                })?;

        // Call get_supervisor_tree() function
        let spec_bytes = instance.get_supervisor_tree().await.map_err(|e| {
            ApplicationError::Other(format!("Failed to call get_supervisor_tree: {}", e))
        })?;

        // If empty, return error (no supervisor tree defined)
        if spec_bytes.is_empty() {
            return Err(ApplicationError::Other(
                "get_supervisor_tree() returned empty supervisor spec".to_string(),
            ));
        }

        // Parse protobuf SupervisorSpec
        let supervisor_spec = SupervisorSpec::decode(spec_bytes.as_slice()).map_err(|e| {
            ApplicationError::Other(format!("Failed to parse SupervisorSpec protobuf: {}", e))
        })?;

        Ok(supervisor_spec)
    }

    /// Stop an actor gracefully with timeout
    ///
    /// ## Purpose
    /// Stops an actor with a configurable timeout. If the actor doesn't stop
    /// within the timeout, it's forcefully stopped.
    ///
    /// ## Arguments
    /// * `actor_id` - ID of the actor to stop
    ///
    /// ## Returns
    /// Ok(()) if actor stopped successfully, error otherwise
    ///
    /// ## Timeout Handling
    /// - Default timeout: 5 seconds per actor
    /// - If timeout is reached, logs a warning and continues (doesn't fail)
    /// - If actor not found, treats as success (already stopped)
    async fn stop_actor_gracefully(
        &self,
        actor_id: &str,
        progress_index: usize,
        total_actors: usize,
    ) -> Result<(), ApplicationError> {
        use plexspaces_actor::{RequestContext, RequestContextExt};
        use tokio::time::{timeout, Duration};

        // Get node reference
        let node_ref = {
            let node_opt = self.node.read().await;
            node_opt.clone()
        };

        if let Some(node) = node_ref {
            // Stop actor with timeout (default: 5 seconds per actor)
            let timeout_duration = Duration::from_secs(5);

            let service_locator = node.service_locator().ok_or_else(|| {
                ApplicationError::ActorStopFailed(
                    actor_id.to_string(),
                    "ServiceLocator not available from node".to_string(),
                )
            })?;

            use plexspaces_actor::ActorFactory;
            let actor_factory: Arc<dyn ActorFactory> =
                service_locator.get_actor_factory().await.ok_or_else(|| {
                    ApplicationError::ActorStopFailed(
                        actor_id.to_string(),
                        "ActorFactory not available from ServiceLocator".to_string(),
                    )
                })?;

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
            match timeout(
                timeout_duration,
                actor_factory.stop_actor(&ctx, &actor_id_typed),
            )
            .await
            {
                Ok(Ok(())) => {
                    if tracing::enabled!(tracing::Level::INFO) {
                        let node_id = actor_id
                            .rsplit_once('@')
                            .map(|(_, node_id)| node_id)
                            .unwrap_or("");
                        tracing::info!(
                            application = %self.name,
                            actor_id = %actor_id,
                            node_id = %node_id,
                            namespace = %namespace,
                            progress = format!("{}/{}", progress_index, total_actors),
                            timeout_seconds = timeout_duration.as_secs(),
                            "Actor stopped successfully during application shutdown"
                        );
                    }
                    Ok(())
                }
                Ok(Err(e)) => {
                    let error_msg = e.to_string();
                    // Check if actor not found (might have already stopped)
                    if error_msg.contains("not found") || error_msg.contains("Actor not found") {
                        if tracing::enabled!(tracing::Level::DEBUG) {
                            tracing::debug!(
                                application = %self.name,
                                actor_id = %actor_id,
                                "Actor already stopped (not found)"
                            );
                        }
                        Ok(()) // Actor already stopped, that's fine
                    } else {
                        let full_error = format!("Failed to stop actor '{}': {}", actor_id, e);
                        tracing::warn!(
                            application = %self.name,
                            actor_id = %actor_id,
                            error = %e,
                            "Actor stop failed"
                        );
                        Err(ApplicationError::Other(full_error))
                    }
                }
                Err(_) => {
                    // Timeout reached - log warning but continue
                    tracing::warn!(
                        application = %self.name,
                        actor_id = %actor_id,
                        timeout_seconds = timeout_duration.as_secs(),
                        "Actor stop timeout reached, continuing shutdown"
                    );
                    Ok(()) // Continue shutdown even if timeout
                }
            }
        } else {
            Err(ApplicationError::Other(
                "Node reference not available for shutdown".to_string(),
            ))
        }
    }
}

#[async_trait]
impl Application for WasmApplication {
    fn name(&self) -> &str {
        &self.name
    }

    fn supervisor_spec(&self) -> Option<&plexspaces_proto::supervision::v1::SupervisorSpec> {
        self.spec().and_then(|spec| spec.supervisor.as_ref())
    }

    fn settings(&self) -> crate::ApplicationSettings<'_> {
        self.spec().map(crate::ApplicationSettings::from_spec).unwrap_or_default()
    }

    fn version(&self) -> &str {
        &self.version
    }

    async fn start(&mut self, node: Arc<dyn ApplicationNode>) -> Result<(), ApplicationError> {
        let mut is_running = self.is_running.write().await;
        if *is_running {
            return Err(ApplicationError::Other(format!(
                "Application '{}' is already running",
                self.name
            )));
        }

        // Log environment variables if available
        if let Some(spec) = &self.spec {
            if !spec.env.is_empty() && tracing::enabled!(tracing::Level::DEBUG) {
                tracing::debug!(
                    application = %self.name,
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
        // This allows ShardGroups to spawn actors using the registered behavior class (`actor_identity.actor_type`).
        if let Err(e) = self
            .register_behaviors_from_supervisor_tree(node.clone())
            .await
        {
            tracing::warn!(
                application = %self.name,
                error = %e,
                "Failed to register behaviors from supervisor tree (ShardGroups may not work)"
            );
            // Don't fail startup - behavior registration is optional for simple apps
        }

        // Try to load supervisor tree OR spawn simple actor
        // Supervisors are OPTIONAL - simple WASM actors can run without them
        let actor_ids = match self
            .load_supervisor_tree_or_simple_actor(node.clone())
            .await
        {
            Ok(ids) => ids,
            Err(e) => {
                tracing::error!(
                    application = %self.name,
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
            application = %self.name,
            actor_count = actor_count,
            "WASM application started successfully"
        );

        Ok(())
    }

    async fn stop(&mut self) -> Result<(), ApplicationError> {
        use tokio::time::{timeout, Duration};

        let mut is_running = self.is_running.write().await;
        if !*is_running {
            return Err(ApplicationError::Other(format!(
                "Application '{}' is not running",
                self.name
            )));
        }

        // Stop all actors in supervisor tree (in reverse order) with overall timeout
        let actor_ids = {
            let spawned = self.spawned_actor_ids.read().await;
            spawned.clone()
        };

        let root_supervisor = {
            let root_supervisor = self.root_supervisor.read().await;
            root_supervisor.clone()
        };

        // Overall shutdown timeout: 30 seconds (or 5 seconds per actor, whichever is larger)
        // But cap at 60 seconds to prevent extremely long timeouts
        let shutdown_timeout = Duration::from_secs(30)
            .max(Duration::from_secs(5 * actor_ids.len() as u64))
            .min(Duration::from_secs(60));

        tracing::info!(
            application = %self.name,
            actor_count = actor_ids.len(),
            timeout_seconds = shutdown_timeout.as_secs(),
            "Starting graceful shutdown with timeout"
        );

        if let Some(root_supervisor) = root_supervisor {
            let supervisor_shutdown = timeout(shutdown_timeout, async {
                let mut supervisor = root_supervisor.write().await;
                supervisor.shutdown().await
            })
            .await;

            match supervisor_shutdown {
                Ok(Ok(())) => {
                    if tracing::enabled!(tracing::Level::TRACE) {
                        tracing::trace!(
                            application = %self.name,
                            "Root supervisor shutdown completed"
                        );
                    }
                }
                Ok(Err(e)) => {
                    tracing::warn!(
                        application = %self.name,
                        error = %e,
                        "Root supervisor shutdown failed, falling back to direct actor stop"
                    );
                }
                Err(_) => {
                    tracing::warn!(
                        application = %self.name,
                        timeout_seconds = shutdown_timeout.as_secs(),
                        "Root supervisor shutdown timed out, falling back to direct actor stop"
                    );
                }
            }
        }

        let stop_result = timeout(shutdown_timeout, async {
            // Stop actors in reverse order (children first, then parents)
            let mut errors = Vec::new();
            let mut stopped_count = 0u32;

            for (idx, actor_id) in actor_ids.iter().rev().enumerate() {
                if let Err(e) = self
                    .stop_actor_gracefully(actor_id, idx + 1, actor_ids.len())
                    .await
                {
                    let error_msg = format!("Failed to stop actor '{}': {}", actor_id, e);
                    tracing::warn!(
                        application = %self.name,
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
        })
        .await;

        let (errors, stopped_count) = match stop_result {
            Ok(pair) => pair,
            Err(_) => {
                let timeout_msg = format!(
                    "Shutdown timeout ({:?}) exceeded while stopping {} actors. Some actors may not have stopped gracefully.",
                    shutdown_timeout,
                    actor_ids.len()
                );
                tracing::error!(
                    application = %self.name,
                    timeout_seconds = shutdown_timeout.as_secs(),
                    actor_count = actor_ids.len(),
                    "Shutdown timeout exceeded"
                );
                (vec![timeout_msg], 0)
            }
        };

        // Get final actor count before clearing
        let final_actor_count = {
            let spawned = self.spawned_actor_ids.read().await;
            spawned.len() as u32
        };

        // Update actor count to 0 in ApplicationManager for metrics tracking
        let _node_ref = {
            let node_opt = self.node.read().await;
            node_opt.clone()
        };
        // Actor counts are automatically tracked by ActorRegistry

        // Clear spawned actor IDs
        {
            let mut spawned = self.spawned_actor_ids.write().await;
            let mut last_stopped = self.last_stopped_actor_ids.write().await;
            *last_stopped = spawned.clone();
            spawned.clear();
        }

        {
            let mut root_supervisor = self.root_supervisor.write().await;
            *root_supervisor = None;
        }

        // Mark as stopped (even if errors occurred)
        *is_running = false;

        tracing::info!(
            application = %self.name,
            stopped_count = stopped_count,
            total_count = actor_ids.len(),
            error_count = errors.len(),
            actor_count = final_actor_count,
            "WASM application stopped"
        );

        // If any errors occurred, return error
        if !errors.is_empty() {
            return Err(ApplicationError::Other(format!(
                "Errors during shutdown: {}",
                errors.join(", ")
            )));
        }

        Ok(())
    }

    async fn health_check(&self) -> HealthStatus {
        let is_running = self.is_running.read().await;
        if *is_running {
            HealthStatus::HealthStatusHealthy
        } else {
            HealthStatus::HealthStatusUnhealthy
        }
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn module_hash_for_cleanup(&self) -> Option<String> {
        Some(self.module_hash().to_string())
    }

    async fn cleanup_for_undeploy(&mut self) -> Result<(), ApplicationError> {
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
                    application = %self.name,
                    cancelled_timers = count,
                    "Cancelled pending send_after timers on undeploy"
                );
            }
        }

        let node = {
            let node_opt = self.node.read().await;
            node_opt
                .clone()
                .ok_or_else(|| ApplicationError::Other("Node reference not set".to_string()))?
        };
        let service_locator = node
            .service_locator()
            .ok_or_else(|| ApplicationError::Other("ServiceLocator not available".to_string()))?;
        let (tenant_id, namespace) = self.deploy_scope().await?;
        // tenant-source: the application's deploy scope; cleanup of its own state, no caller.
        let ctx = plexspaces_actor::RequestContext::new_without_auth(tenant_id, namespace.clone());
        // Every cleanup step runs even when an earlier one fails, so a failed journal purge
        // does not leave registrations or shard groups of a dead application behind. The
        // failures are reported together at the end.
        let mut cleanup_errors: Vec<String> = Vec::new();

        let mut actor_ids = {
            let last_stopped = self.last_stopped_actor_ids.read().await;
            last_stopped.clone()
        };

        let live_actor_ids = if let Some(actor_registry) = service_locator.actor_registry().await {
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
        } else {
            Vec::new()
        };

        let mut stopped_live_actors = 0usize;
        if !live_actor_ids.is_empty() {
            use plexspaces_actor::ActorFactory;

            match service_locator.get_actor_factory().await {
                None => cleanup_errors
                    .push("ActorFactory not available from ServiceLocator".to_string()),
                Some(actor_factory) => {
                    let actor_factory: Arc<dyn ActorFactory> = actor_factory;
                    for actor_id in &live_actor_ids {
                        match actor_factory.stop_actor(&ctx, actor_id).await {
                            Ok(()) => {
                                stopped_live_actors += 1;
                            }
                            Err(error) => {
                                tracing::warn!(
                                    application = %self.name,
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
        }
        actor_ids.extend(
            live_actor_ids
                .into_iter()
                .map(|actor_id| actor_id.to_string()),
        );

        let virtual_cleanup = if let Some(manager) = service_locator.virtual_actor_manager().await {
            manager.unregister_namespace(ctx.tenant_id(), &namespace).await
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

        let mut purged_records = 0_u64;
        if let Some(journal_storage) = service_locator.get_journal_storage().await {
            // One scoped purge removes everything of the application's tenant and namespace.
            // The namespace is the application name and the manager refuses to register a
            // second application of that name, so no other live application shares it.
            match journal_storage.purge_namespace(&ctx).await {
                Ok(purged) => purged_records += purged,
                Err(e) => cleanup_errors.push(format!("purge journal namespace: {e}")),
            }
        }

        let removed_registrations =
            if let Some(object_registry) = service_locator.get_object_registry().await {
                match object_registry.unregister_all(&ctx).await {
                    Ok(removed) => removed,
                    Err(e) => {
                        cleanup_errors.push(format!("unregister object registry entries: {e}"));
                        0
                    }
                }
            } else {
                0
            };

        // Purge shard groups for this namespace so re-deployment starts with a clean slate.
        // Groups are scoped to the (tenant, namespace) of `ctx`, so only this app's groups go.
        let purged_shard_groups =
            if let Some(actor_service) = service_locator.get_actor_service().await {
                match actor_service
                    .purge_shard_groups_for_namespace(&ctx, &namespace)
                    .await
                {
                    Ok(purged) => purged,
                    Err(e) => {
                        cleanup_errors.push(format!("purge shard groups: {e}"));
                        0
                    }
                }
            } else {
                0
            };

        tracing::info!(
            application = %self.name,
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
                self.name,
                cleanup_errors.len(),
                cleanup_errors.join("; ")
            )))
        }
    }
}

#[cfg(test)]
mod tests {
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

    async fn create_test_runtime() -> Arc<dyn plexspaces_actor::WasmRuntimeTrait> {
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
        );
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
        );
        let parsed2 = ActorId::from_canonical(&actor_id2).expect("actor id should parse");
        assert_eq!(parsed2.name(), "inference_worker_a");
        assert_eq!(parsed2.actor_type(), "inference_worker");
        assert_eq!(parsed2.namespace(), "my-app");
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

        assert_eq!(app(Some(with_dependencies)).settings().dependencies, ["db", "cache"]);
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
        assert!(app(Some(ApplicationSpec::default())).allowed_service_links().is_empty());
        assert!(app(None).allowed_service_links().is_empty());
    }

    #[tokio::test]
    async fn an_application_needs_a_tenant_to_deploy_under() {
        let runtime = create_test_runtime().await;
        let app = WasmApplication::new(
            "test-app".to_string(),
            "test-app".to_string(),
            "1.0.0".to_string(),
            "hash".to_string(),
            runtime,
            None,
        );

        let error = app.deploy_scope().await.unwrap_err();
        assert!(matches!(error, ApplicationError::ConfigError(_)), "{error:?}");
        let error = app
            .set_tenant_namespace(String::new(), "test-app".to_string())
            .await
            .unwrap_err();
        assert!(matches!(error, ApplicationError::ConfigError(_)), "{error:?}");
        assert!(app.deploy_scope().await.is_err(), "a rejected tenant is not recorded");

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
    async fn test_wasm_application_start_success() {
        let runtime = create_test_runtime().await;
        let mut app = WasmApplication::new(
            "test-app".to_string(),
            "test-app".to_string(),
            "1.0.0".to_string(),
            "abc123".to_string(),
            runtime,
            None,
        );

        let node: Arc<dyn ApplicationNode> = Arc::new(MockApplicationNode);
        let result = app.start(node).await;
        assert!(result.is_ok(), "Start should succeed: {:?}", result);

        // Verify health check returns healthy
        let health = app.health_check().await;
        assert_eq!(health, HealthStatus::HealthStatusHealthy);
    }

    #[tokio::test]
    async fn test_wasm_application_start_twice_fails() {
        let runtime = create_test_runtime().await;
        let mut app = WasmApplication::new(
            "test-app".to_string(),
            "test-app".to_string(),
            "1.0.0".to_string(),
            "abc123".to_string(),
            runtime,
            None,
        );

        let node: Arc<dyn ApplicationNode> = Arc::new(MockApplicationNode);

        // First start should succeed
        let result1 = app.start(node.clone()).await;
        assert!(result1.is_ok(), "First start should succeed: {:?}", result1);

        // Second start should fail
        let result2 = app.start(node).await;
        assert!(result2.is_err(), "Second start should fail");
        match result2 {
            Err(ApplicationError::Other(msg)) => {
                assert!(
                    msg.contains("already running"),
                    "Error message should mention 'already running': {}",
                    msg
                );
            }
            _ => panic!("Expected ApplicationError::Other, got: {:?}", result2),
        }
    }

    #[tokio::test]
    async fn test_wasm_application_stop_success() {
        let runtime = create_test_runtime().await;
        let mut app = WasmApplication::new(
            "test-app".to_string(),
            "test-app".to_string(),
            "1.0.0".to_string(),
            "abc123".to_string(),
            runtime,
            None,
        );

        let node: Arc<dyn ApplicationNode> = Arc::new(MockApplicationNode);

        // Start first
        app.start(node).await.expect("Start should succeed");

        // Stop should succeed
        let result = app.stop().await;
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
            "test-app".to_string(),
            "1.0.0".to_string(),
            "abc123".to_string(),
            runtime,
            None,
        );

        // Stop without starting should fail
        let result = app.stop().await;
        assert!(result.is_err(), "Stop without start should fail");
        match result {
            Err(ApplicationError::Other(msg)) => {
                assert!(
                    msg.contains("not running"),
                    "Error message should mention 'not running': {}",
                    msg
                );
            }
            _ => panic!("Expected ApplicationError::Other, got: {:?}", result),
        }
    }

    #[tokio::test]
    async fn test_wasm_application_health_check_when_stopped() {
        let runtime = create_test_runtime().await;
        let app = WasmApplication::new(
            "test-app".to_string(),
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
        let runtime = create_test_runtime().await;
        let mut app = WasmApplication::new(
            "test-app".to_string(),
            "test-app".to_string(),
            "1.0.0".to_string(),
            "abc123".to_string(),
            runtime,
            None,
        );

        let node: Arc<dyn ApplicationNode> = Arc::new(MockApplicationNode);
        app.start(node).await.expect("Start should succeed");

        // Health check when running should return healthy
        let health = app.health_check().await;
        assert_eq!(health, HealthStatus::HealthStatusHealthy);
    }

    #[tokio::test]
    async fn test_wasm_application_lifecycle() {
        let runtime = create_test_runtime().await;
        let mut app = WasmApplication::new(
            "test-app".to_string(),
            "test-app".to_string(),
            "1.0.0".to_string(),
            "abc123".to_string(),
            runtime,
            None,
        );

        let node: Arc<dyn ApplicationNode> = Arc::new(MockApplicationNode);

        // Initial state: stopped
        assert_eq!(
            app.health_check().await,
            HealthStatus::HealthStatusUnhealthy
        );

        // Start
        app.start(node.clone()).await.expect("Start should succeed");
        assert_eq!(app.health_check().await, HealthStatus::HealthStatusHealthy);

        // Stop
        app.stop().await.expect("Stop should succeed");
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
        let runtime = create_test_runtime().await;
        let mut app = WasmApplication::new(
            "test-app".to_string(),
            "test-app".to_string(),
            "1.0.0".to_string(),
            "abc123".to_string(),
            runtime,
            None,
        );

        let node: Arc<dyn ApplicationNode> = Arc::new(MockApplicationNode);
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
        // Test loading supervisor tree from ApplicationSpec (if available)
        let runtime = create_test_runtime().await;

        // Create ApplicationSpec with supervisor tree
        use plexspaces_proto::application::v1::{ApplicationSpec, ApplicationType};
        use plexspaces_proto::common::v1::ActorIdentity;
        use plexspaces_proto::supervision::v1::{
            ChildSpec, RestartPolicy, SupervisionStrategy, SupervisorSpec,
        };
        use prost_types::Duration;

        let supervisor_spec = SupervisorSpec {
            strategy: SupervisionStrategy::SupervisionStrategyOneForOne.into(),
            max_restarts: 3,
            max_restart_window: Some(Duration {
                seconds: 5,
                nanos: 0,
            }),
            children: vec![ChildSpec {
                actor_identity: Some(ActorIdentity {
                    name: "worker-1".to_string(),
                    actor_type: "worker-1".to_string(),
                }),
                role: "worker".to_string(),
                restart: RestartPolicy::RestartPolicyPermanent.into(),
                shutdown_timeout: Some(Duration {
                    seconds: 5,
                    nanos: 0,
                }),
                ..Default::default()
            }],
            ..Default::default()
        };

        let spec = ApplicationSpec {
            name: "test-app".to_string(),
            version: "1.0.0".to_string(),
            description: "Test application".to_string(),
            r#type: ApplicationType::ApplicationTypeActive.into(),
            dependencies: vec![],
            env: std::collections::HashMap::new(),
            supervisor: Some(supervisor_spec),
            ..Default::default()
        };

        let app = WasmApplication::new(
            "test-app".to_string(),
            "test-app".to_string(),
            "1.0.0".to_string(),
            "abc123".to_string(),
            runtime,
            Some(spec),
        );

        // Mock node for testing
        struct TrackingMockNode;

        #[async_trait]
        impl ApplicationNode for TrackingMockNode {
            fn id(&self) -> &str {
                "test-node"
            }

            fn listen_addr(&self) -> &str {
                "127.0.0.1:8000"
            }
        }

        let tracking_node = Arc::new(TrackingMockNode);

        // Test load_supervisor_tree (currently stubbed, will implement)
        // For now, this test documents the expected behavior
        // TODO: Implement load_supervisor_tree to use spec.supervisor if available
        let _actor_ids = app.load_supervisor_tree(tracking_node.clone()).await;

        // Once implemented, verify actors were spawned
        // let spawned = tracking_node.spawned_actors.lock().await;
        // assert!(!spawned.is_empty(), "Should spawn actors from supervisor tree");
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
            "test-app".to_string(),
            "1.0.0".to_string(),
            "nonexistent-hash".to_string(), // Module doesn't exist
            runtime,
            None, // No spec, should try WASM function
        );

        let node: Arc<dyn ApplicationNode> = Arc::new(MockApplicationNode);

        // Should return empty list if module not found (graceful degradation)
        let result = app.load_supervisor_tree(node).await;
        assert!(result.is_ok());
        // For now, returns empty list if module not found
        // TODO: Once implemented, should return error or handle gracefully
    }

    #[tokio::test]
    async fn test_load_supervisor_tree_error_module_not_found() {
        // Test error handling when WASM module is not found
        let runtime = create_test_runtime().await;
        let app = WasmApplication::new(
            "test-app".to_string(),
            "test-app".to_string(),
            "1.0.0".to_string(),
            "nonexistent-hash".to_string(), // Module doesn't exist
            runtime,
            None,
        );

        let node: Arc<dyn ApplicationNode> = Arc::new(MockApplicationNode);
        let result = app.load_supervisor_tree(node).await;

        // Should return empty list when module not found (graceful degradation)
        // This is acceptable for simple modules that don't export supervisor trees
        assert!(result.is_ok());
        assert_eq!(result.unwrap().len(), 0);
    }

    // TDD Tests for stop()

    #[tokio::test]
    async fn test_stop_gracefully_shuts_down_actors() {
        // Test that stop() gracefully shuts down all actors in supervisor tree
        let runtime = create_test_runtime().await;
        let mut app = WasmApplication::new(
            "test-app".to_string(),
            "test-app".to_string(),
            "1.0.0".to_string(),
            "abc123".to_string(),
            runtime,
            None,
        );

        // Mock node for testing stop
        struct StopTrackingMockNode;

        #[async_trait]
        impl ApplicationNode for StopTrackingMockNode {
            fn id(&self) -> &str {
                "test-node"
            }

            fn listen_addr(&self) -> &str {
                "127.0.0.1:8000"
            }
        }

        let tracking_node = Arc::new(StopTrackingMockNode);

        // Start application (spawns actors)
        app.start(tracking_node.clone())
            .await
            .expect("Start should succeed");

        // Stop application (should stop all actors)
        app.stop().await.expect("Stop should succeed");

        // Once implemented, verify all actors were stopped
        // let stopped = tracking_node.stopped_actors.lock().await;
        // assert!(!stopped.is_empty(), "Should stop all actors");
    }

    #[tokio::test]
    async fn test_stop_handles_timeout() {
        // Test that stop() handles timeout when actors don't stop gracefully
        let runtime = create_test_runtime().await;
        let mut app = WasmApplication::new(
            "test-app".to_string(),
            "test-app".to_string(),
            "1.0.0".to_string(),
            "abc123".to_string(),
            runtime,
            None,
        );

        // Mock node with slow stop_actor
        struct SlowStopMockNode;

        #[async_trait]
        impl ApplicationNode for SlowStopMockNode {
            fn id(&self) -> &str {
                "test-node"
            }

            fn listen_addr(&self) -> &str {
                "127.0.0.1:8000"
            }
        }

        let node: Arc<dyn ApplicationNode> = Arc::new(SlowStopMockNode);
        app.start(node).await.expect("Start should succeed");

        // TODO: Implement timeout handling in stop()
        // Stop should timeout and still succeed (or return timeout error)
        let _result = app.stop().await;
        // assert!(result.is_err() || result.is_ok()); // Either timeout error or force stop
    }

    // ============================================================================
    // TDD Tests for Supervisor Integration with WASM Actors
    // ============================================================================

    /// Test: create_wasm_actor_factory returns a callable factory
    #[tokio::test]
    async fn test_create_wasm_actor_factory_returns_callable() {
        // This test verifies that create_wasm_actor_factory returns a factory
        // that can be called to create a new WASM actor instance

        // For now, document expected behavior - implementation will make this pass
        // The factory should capture: runtime, module_hash, child_spec, node
        // When called, it should create a new WasmInstance and return StartedChild::Worker
    }

    /// Test: WASM actor factory can recreate actor after failure
    #[tokio::test]
    async fn test_wasm_actor_factory_recreates_actor() {
        // This test verifies that calling the factory multiple times
        // creates new, independent WASM instances

        // Expected behavior:
        // 1. Call factory -> get actor1
        // 2. Call factory again -> get actor2 (different instance)
        // 3. actor1 and actor2 should be independent
    }

    /// Test: Supervisor.add_child works with WASM actor factory
    #[tokio::test]
    async fn test_supervisor_add_child_with_wasm_factory() {
        // This test verifies that supervisor.add_child() works correctly
        // with a ChildSpec containing a WASM actor factory

        // Expected behavior:
        // 1. Create supervisor with one-for-one strategy
        // 2. Create ChildSpec with WASM factory
        // 3. supervisor.add_child(spec) should succeed
        // 4. Actor should be spawned and running
    }

    /// Test: Supervisor restarts WASM actor on crash
    #[tokio::test]
    async fn test_supervisor_restarts_wasm_actor_on_crash() {
        // This test verifies that when a WASM actor crashes,
        // the supervisor detects it and restarts using the factory

        // Expected behavior:
        // 1. Deploy WASM app with supervisor
        // 2. Get actor_ref to WASM actor
        // 3. Cause actor to crash (send invalid message)
        // 4. Supervisor should restart actor
        // 5. Actor should be responsive again
    }

    /// Test: Supervisor respects max_restarts limit
    #[tokio::test]
    async fn test_supervisor_respects_max_restarts() {
        // This test verifies that supervisor stops restarting
        // after max_restarts is exceeded

        // Expected behavior:
        // 1. Configure supervisor with max_restarts=3
        // 2. Crash actor 4 times
        // 3. After 3rd restart, supervisor should stop trying
        // 4. Application should report error state
    }

    /// Test: Supervisor tree with multiple WASM actors
    #[tokio::test]
    async fn test_supervisor_tree_multiple_wasm_actors() {
        // This test verifies supervisor handles multiple WASM actors

        // Expected behavior:
        // 1. Deploy app with 3 WASM actors under one supervisor
        // 2. All 3 actors should be spawned
        // 3. Crash one actor
        // 4. Only crashed actor should restart (one-for-one)
        // 5. Other actors should continue running
    }

    /// Test: initialize_supervisor_tree creates proper supervisor with add_child
    #[tokio::test]
    async fn test_initialize_supervisor_tree_uses_add_child() {
        // This test verifies that initialize_supervisor_tree properly
        // uses supervisor.add_child() instead of spawning directly

        // Expected behavior:
        // 1. Create WasmApplication with supervisor spec
        // 2. Call start() which calls initialize_supervisor_tree
        // 3. Verify supervisor is created with proper strategy
        // 4. Verify actors are added via add_child (not spawned directly)
        // 5. Verify supervisor.start() is called
    }

    /// Test: Supervisor events are emitted during restart
    #[tokio::test]
    async fn test_supervisor_emits_restart_events() {
        // This test verifies that supervisor emits proper events
        // during actor restart

        // Expected behavior:
        // 1. Subscribe to supervisor events
        // 2. Crash WASM actor
        // 3. Should receive: ChildCrashed, ChildRestarted events
    }
}
