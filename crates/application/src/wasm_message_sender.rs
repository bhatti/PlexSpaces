// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! WASM GuestMessageSender implementation
//!
//! Bridges WASM host function calls to the actor framework.
//! Implements [`plexspaces_wasm_runtime::GuestMessageSender`] using:
//! - `ActorRegistry` for `tell` and `ask` so passivated virtual actors are reactivated (`tell`
//!   uses the sender actor’s registered tenant/namespace as `RequestContext`)
//! - ActorFactory for stop_actor with tenant isolation
//!
//! Actor IDs follow the canonical `{name}//{actor_type}::{namespace}@{node_id}` format (e.g.,
//! `parameter-server:ray-ps@test-node`). The actor registry stores and looks
//! up actors by their full ID — callers must always provide fully-qualified
//! IDs. The WASM host bridge passes IDs through unchanged.

use async_trait::async_trait;
use plexspaces_actor::ActorRegistryError;
use plexspaces_actor::ActorService;
use plexspaces_common::{canonical_node_address_key, dialable_node_address, AppGrant};
use plexspaces_proto::actor::v1::{
    AllReduceShardGroupRequest, AllReduceShardGroupResponse, BarrierShardGroupRequest,
    BarrierShardGroupResponse, BroadcastShardGroupRequest, BroadcastShardGroupResponse,
    BulkUpdateShardGroupRequest, BulkUpdateShardGroupResponse, CreateShardGroupRequest,
    CreateShardGroupResponse, MapShardGroupRequest, MapShardGroupResponse, ReduceShardGroupRequest,
    ReduceShardGroupResponse, ScatterGatherRequest, ScatterGatherResponse, SpawnActorsRequest,
    SpawnActorsResponse,
};
use plexspaces_proto::application::v1::{
    application_service_client::ApplicationServiceClient, ApplicationInfo, ApplicationMetrics,
    GetApplicationStatusRequest,
};
use plexspaces_proto::common::v1::Message;
use plexspaces_proto::node::v1::NodeRegistration;
use plexspaces_wasm_runtime::{GuestMessageSender, GuestSendError, SendErrorKind};
use std::sync::Arc;
use tracing::{debug, instrument, trace, warn};

/// MessageSender implementation that delegates WASM host function calls to the actor framework.
///
/// Created per WASM application and shared by all actors within that application.
/// Thread-safe: all fields are Arc-wrapped.
pub struct ActorServiceMessageSender {
    actor_service: Arc<dyn ActorService + Send + Sync>,
    service_locator: Arc<dyn plexspaces_actor::ServiceLocator>,
    /// Tenant of the application this sender serves. Every host call of its actors runs in
    /// this tenant; the caller actor only contributes its namespace.
    tenant_id: String,
    /// What the application declared; its `allowed_namespaces` extend the calling actor's own
    /// namespace in the context every host call runs under.
    grant: AppGrant,
    /// Monitor reference mapping: (watcher, monitor_ref_u64) -> (target_id, monitor_ref_string).
    /// Used to convert between WIT u64 refs and framework string refs; keyed by the watcher
    /// because the sender is shared by every actor of the application.
    monitor_refs:
        Arc<tokio::sync::RwLock<std::collections::HashMap<(String, u64), (String, String)>>>,
    /// Source of the u64 refs: a counter never repeats, unlike a hash of the string ref.
    next_monitor_ref: std::sync::atomic::AtomicU64,
}

/// Turns the registry's ask outcome into the guest-facing payload or error text, logging
/// either way. Owns the reply side of `ActorServiceMessageSender::ask`.
fn ask_reply_payload(
    outcome: Result<Message, ActorRegistryError>,
    request_id: &str,
    from: &str,
    to: &str,
) -> Result<Vec<u8>, GuestSendError> {
    match outcome {
        Ok(reply) => {
            debug!(
                request_id = %request_id,
                reply_id = %reply.id,
                sender_id = %from,
                recipient_id = %to,
                reply_sender = %reply.sender_id,
                reply_receiver = %reply.receiver_id,
                reply_len = reply.payload.len(),
                "WASM ask: reply received"
            );
            Ok(reply.payload)
        }
        Err(e) => {
            warn!(
                request_id = %request_id,
                sender_id = %from,
                recipient_id = %to,
                error = %e,
                "WASM ask: failed"
            );
            let kind = send_error_kind(&e);
            Err(GuestSendError::new(kind, format!("Ask failed: {}", e)))
        }
    }
}

/// What a guest or the outbox dispatcher can act on in a registry failure: backpressure
/// (retry later), a missed reply deadline, a missing target, or anything else. Decided here,
/// where the typed error is still known, so no consumer matches on error text.
fn send_error_kind(error: &ActorRegistryError) -> SendErrorKind {
    match error {
        ActorRegistryError::MailboxFull { .. }
        | ActorRegistryError::TooManyAsksInFlight
        | ActorRegistryError::LimitReached(_) => SendErrorKind::ResourceExhausted,
        ActorRegistryError::Timeout => SendErrorKind::Timeout,
        ActorRegistryError::ActorNotFound(_) => SendErrorKind::ActorNotFound,
        _ => SendErrorKind::Internal,
    }
}

/// The classified error of a failed tell: [`send_error_kind`] plus [`tell_failure_text`].
fn tell_failure(error: ActorRegistryError) -> GuestSendError {
    GuestSendError::new(send_error_kind(&error), tell_failure_text(error))
}

/// The error text a WASM guest sees for a failed tell: a full mailbox keeps its retry hint
/// behind the `RESOURCE_EXHAUSTED` prefix guests match on.
fn tell_failure_text(error: ActorRegistryError) -> String {
    if let ActorRegistryError::MailboxFull { retry_after_ms, .. } = error {
        return format!("RESOURCE_EXHAUSTED: mailbox full (retry_after_ms={retry_after_ms})");
    }
    error.to_string()
}

/// The error text a WASM guest sees for a failed `operation`: `"<operation> failed:
/// <CodeName>: <message>"` for a `tonic::Status`, whose own Display would also print its
/// details and metadata (internal wire data); any other error keeps its Display.
fn operation_failure_text(operation: &str, error: &(dyn std::error::Error + 'static)) -> String {
    match error.downcast_ref::<tonic::Status>() {
        Some(status) => format!(
            "{operation} failed: {:?}: {}",
            status.code(),
            status.message()
        ),
        None => format!("{operation} failed: {error}"),
    }
}

impl ActorServiceMessageSender {
    /// Create new MessageSender from ActorService
    pub fn new(
        actor_service: Arc<dyn ActorService + Send + Sync>,
        service_locator: Arc<dyn plexspaces_actor::ServiceLocator>,
        tenant_id: String,
        grant: AppGrant,
    ) -> Self {
        Self {
            actor_service,
            service_locator,
            tenant_id,
            grant,
            monitor_refs: Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
            next_monitor_ref: std::sync::atomic::AtomicU64::new(1),
        }
    }

    async fn local_node_id(&self) -> Result<String, String> {
        self.service_locator
            .get_node_config()
            .await
            .filter(|c| !c.id.is_empty())
            .map(|c| c.id)
            .ok_or_else(|| "NodeConfig not found in ServiceLocator".to_string())
    }

    fn normalize_node_address(address: &str) -> String {
        dialable_node_address(address)
    }

    /// The registry, the sender's scope, the resolved target and the message of a tell, shared
    /// by the direct and the durable send so both carry the same message.
    async fn prepare_tell(
        &self,
        from: &str,
        to: &str,
        message_type: &str,
        message: &[u8],
        idempotency_key: &str,
        conflict_resolution: i32,
    ) -> Result<
        (
            Arc<plexspaces_actor::ActorRegistry>,
            plexspaces_actor::RequestContext,
            plexspaces_actor::ActorId,
            Message,
        ),
        String,
    > {
        let registry = self
            .service_locator
            .actor_registry()
            .await
            .ok_or_else(|| "ActorRegistry not found in ServiceLocator".to_string())?;
        let ctx = self.request_context_from_sender_actor(from)?;
        let to_id = registry.resolve_actor_id(&ctx, to).await?;
        let msg = Message {
            id: ulid::Ulid::new().to_string(),
            payload: message.to_vec(),
            sender_id: from.to_string(),
            receiver_id: to_id.to_string(),
            message_type: message_type.to_string(),
            idempotency_key: idempotency_key.to_string(),
            conflict_resolution,
            ..Default::default()
        };
        Ok((registry, ctx, to_id, msg))
    }

    /// Request scope of a WASM caller: the application's tenant and the namespace of the
    /// calling actor (taken from its canonical id). Used so monitor registration stores a real
    /// [`plexspaces_actor::RequestContext`] for cross-node `__DOWN__` routing.
    fn request_context_from_sender_actor(
        &self,
        from: &str,
    ) -> Result<plexspaces_actor::RequestContext, String> {
        use plexspaces_actor::{ActorId, RequestContext, RequestContextExt};

        let sender_id = ActorId::from_canonical(from)
            .map_err(|e| format!("Invalid canonical sender actor ID '{from}': {e}"))?;
        // The deployed-code context: the application's tenant, the calling actor's own namespace
        // and the declared extras (docs/security.md, "Namespaces confine API callers and deployed
        // code").
        Ok(RequestContext::deployed_code(
            self.tenant_id.clone(),
            sender_id.namespace().to_string(),
            &self.grant.allowed_namespaces,
        ))
    }

    /// The node's task service and the deployed-code scope of the calling actor.
    async fn task_service_for(
        &self,
        from: &str,
    ) -> Result<
        (
            Arc<dyn plexspaces_common::task_service::BackgroundTaskService>,
            plexspaces_actor::RequestContext,
        ),
        String,
    > {
        let tasks = self
            .service_locator
            .get_task_service()
            .await
            .ok_or_else(|| {
                plexspaces_wasm_runtime::host_functions::TASKS_UNAVAILABLE.to_string()
            })?;
        Ok((tasks, self.request_context_from_sender_actor(from)?))
    }

    /// Every registered node, mapped to the error text of a failed listing.
    async fn all_registered_nodes(
        registry: &dyn plexspaces_actor::NodeRegistryTrait,
        ctx: &plexspaces_actor::RequestContext,
    ) -> Result<Vec<NodeRegistration>, String> {
        plexspaces_actor::list_all_nodes(registry, ctx, None)
            .await
            .map_err(|e| format!("NodeRegistry list failed: {}", e))
    }

    /// Resolves `target` for a call of `caller`.
    ///
    /// Decision: a tenant caller reaches only a registered full node, found by `lookup_node`
    /// (cache and SWIM) by id or address; anything else is refused and never dialed, and no
    /// cluster listing runs for it. Rejected: dialing any address-like string (a tenant could
    /// probe the network). docs/security.md, "Thin node registration".
    async fn resolve_node_endpoint(
        &self,
        caller: &plexspaces_actor::RequestContext,
        target: &str,
    ) -> Result<(String, String), String> {
        use plexspaces_actor::RequestContextExt;

        let registry = self
            .service_locator
            .get_node_registry()
            .await
            .ok_or_else(|| "NodeRegistry not found in ServiceLocator".to_string())?;
        if !caller.is_system_admin() {
            return match registry
                .lookup_node(caller, target)
                .await
                .map_err(|e| format!("NodeRegistry lookup failed: {}", e))?
            {
                Some(registration)
                    if !plexspaces_common::is_thin_node_id(&registration.node_id) =>
                {
                    Ok((
                        registration.node_id,
                        Self::normalize_node_address(&registration.node_address),
                    ))
                }
                _ => Err(format!("Node not found: {}", target)),
            };
        }
        let ctx = self
            .service_locator
            .request_context_for_system_operations()
            .await;
        if let Some(registration) = registry
            .lookup_node(&ctx, target)
            .await
            .map_err(|e| format!("NodeRegistry lookup failed: {}", e))?
        {
            return Ok((
                registration.node_id,
                Self::normalize_node_address(&registration.node_address),
            ));
        }

        // Decision: the full listing runs only for an address, the one thing the id lookup above
        // cannot match; a miss on a plain name must not cost a cluster-wide read (docs/security.md).
        if plexspaces_actor::looks_like_node_address(target) {
            let registrations = Self::all_registered_nodes(registry.as_ref(), &ctx).await?;
            if let Some(registration) =
                plexspaces_actor::matching_node_registration(target, &registrations)
            {
                return Ok((
                    registration.node_id.clone(),
                    Self::normalize_node_address(&registration.node_address),
                ));
            }
            let normalized = Self::normalize_node_address(target);
            return Ok((normalized.clone(), normalized));
        }

        Err(format!("Node not found: {}", target))
    }

    /// The endpoint of `target`; a tenant caller whose target does not resolve is refused, a
    /// system caller falls back to the target as an address.
    async fn resolve_or_refuse(
        &self,
        caller: &plexspaces_actor::RequestContext,
        target: &str,
    ) -> Result<Option<(String, String)>, String> {
        use plexspaces_actor::RequestContextExt;

        match self.resolve_node_endpoint(caller, target).await {
            Ok(found) => Ok(Some(found)),
            Err(error) if !caller.is_system_admin() => Err(error),
            Err(_) => Ok(None),
        }
    }

    /// The registered nodes a system caller may probe; a tenant caller gets none (no listing).
    async fn known_node_endpoints(
        &self,
        caller: &plexspaces_actor::RequestContext,
    ) -> Result<Vec<(String, String)>, String> {
        use plexspaces_actor::RequestContextExt;

        if !caller.is_system_admin() {
            return Ok(Vec::new());
        }
        let ctx = self
            .service_locator
            .request_context_for_system_operations()
            .await;
        let registry = self
            .service_locator
            .get_node_registry()
            .await
            .ok_or_else(|| "NodeRegistry not found in ServiceLocator".to_string())?;
        let registrations = Self::all_registered_nodes(registry.as_ref(), &ctx).await?;
        Ok(registrations
            .into_iter()
            .map(|registration| {
                (
                    registration.node_id,
                    Self::normalize_node_address(&registration.node_address),
                )
            })
            .collect())
    }

    /// Asks the node at `connection_target` for the status of the application `application_id`
    /// of the tenant of `ctx`. The tenant travels with the call (delegated by this node), because
    /// the peer resolves application names per tenant.
    async fn fetch_remote_application_status(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        application_id: &str,
        connection_target: &str,
    ) -> Result<(ApplicationInfo, String, String), String> {
        let clients = self
            .service_locator
            .get_clients_manager()
            .await
            .ok_or_else(|| "ClientsManager not initialized".to_string())?;
        let channel = clients
            .application_service_client(ctx, connection_target)
            .await
            .map_err(|e| e.to_string())?;
        let mut client = plexspaces_actor::grpc_client!(ApplicationServiceClient, channel);
        let response = client
            .get_application_status(plexspaces_actor::scoped_request(
                ctx,
                GetApplicationStatusRequest {
                    request_id: ulid::Ulid::new().to_string(),
                    application_id: application_id.to_string(),
                },
            ))
            .await
            .map_err(|e| format!("GetApplicationStatus failed: {}", e.message()))?
            .into_inner();
        let info = response.application.ok_or_else(|| {
            response
                .error
                .unwrap_or_else(|| "Application status missing".to_string())
        })?;
        let response_node_id = if response.node_id.is_empty() {
            connection_target.to_string()
        } else {
            response.node_id
        };
        let response_node_address = if response.node_address.is_empty() {
            Self::normalize_node_address(connection_target)
        } else {
            Self::normalize_node_address(&response.node_address)
        };
        Ok((info, response_node_id, response_node_address))
    }
}

#[async_trait]
impl GuestMessageSender for ActorServiceMessageSender {
    async fn send_message(
        &self,
        from: &str,
        to: &str,
        message_type: &str,
        message: &[u8],
    ) -> Result<(), GuestSendError> {
        use plexspaces_actor::ActorRegistry;

        trace!(from = %from, to = %to, message_type = %message_type, "WASM send_message (tell)");

        // Route through ActorRegistry so virtual actors are reactivated if passivated.
        // This is the canonical tell path — do NOT use actor_service.send() directly here,
        // as that bypasses virtual actor activation owned by the registry.
        let registry: Arc<ActorRegistry> = self
            .service_locator
            .actor_registry()
            .await
            .ok_or_else(|| "ActorRegistry not found in ServiceLocator".to_string())?;
        let ctx = self.request_context_from_sender_actor(from)?;
        // resolve_actor_id handles canonical, "type:name", and bare-type addressing.
        let to_id = registry.resolve_actor_id(&ctx, to).await?;
        let msg = Message {
            id: ulid::Ulid::new().to_string(),
            payload: message.to_vec(),
            sender_id: from.to_string(),
            receiver_id: to_id.to_string(),
            message_type: message_type.to_string(),
            ..Default::default()
        };
        registry.tell(&ctx, &to_id, msg).await.map_err(tell_failure)
    }

    async fn send_message_ex(
        &self,
        from: &str,
        to: &str,
        message_type: &str,
        message: &[u8],
        idempotency_key: &str,
        conflict_resolution: i32,
    ) -> Result<(), GuestSendError> {
        trace!(from = %from, to = %to, message_type = %message_type, idempotency_key = %idempotency_key, "WASM send_message_ex (tell with meta)");

        let (registry, ctx, to_id, msg) = self
            .prepare_tell(
                from,
                to,
                message_type,
                message,
                idempotency_key,
                conflict_resolution,
            )
            .await?;
        registry.tell(&ctx, &to_id, msg).await.map_err(tell_failure)
    }

    async fn send_message_durable(
        &self,
        from: &str,
        to: &str,
        message_type: &str,
        message: &[u8],
        idempotency_key: &str,
        conflict_resolution: i32,
    ) -> Result<(), String> {
        let outbox = self
            .service_locator
            .get_outbox_service()
            .await
            .ok_or_else(|| {
                plexspaces_wasm_runtime::host_functions::OUTBOX_UNAVAILABLE.to_string()
            })?;
        let (_, ctx, to_id, msg) = self
            .prepare_tell(
                from,
                to,
                message_type,
                message,
                idempotency_key,
                conflict_resolution,
            )
            .await?;
        // The direct path checks this before it delivers; queueing must not widen it.
        plexspaces_actor::ActorRegistry::authorize_target_namespace(&ctx, &to_id)
            .map_err(tell_failure_text)?;
        outbox
            .enqueue(&ctx, to_id.node_id(), msg)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    async fn task_submit(
        &self,
        from: &str,
        queue: &str,
        method: &str,
        payload: &[u8],
        idempotency_key: &str,
        delay_ms: u64,
    ) -> Result<String, String> {
        let (tasks, ctx) = self.task_service_for(from).await?;
        let spec = plexspaces_proto::tasks::v1::TaskSpec {
            queue_name: queue.to_string(),
            method: method.to_string(),
            payload: payload.to_vec(),
            idempotency_key: idempotency_key.to_string(),
            initial_delay: (delay_ms > 0).then(|| prost_types::Duration {
                seconds: (delay_ms / 1000) as i64,
                nanos: ((delay_ms % 1000) * 1_000_000) as i32,
            }),
            ..Default::default()
        };
        tasks.submit(&ctx, spec).await.map_err(guest_task_error)
    }

    async fn task_get(&self, from: &str, task_id: &str) -> Result<Vec<u8>, String> {
        let (tasks, ctx) = self.task_service_for(from).await?;
        let record = tasks.get(&ctx, task_id).await.map_err(guest_task_error)?;
        Ok(prost::Message::encode_to_vec(&record))
    }

    async fn task_cancel(&self, from: &str, task_id: &str) -> Result<(), String> {
        let (tasks, ctx) = self.task_service_for(from).await?;
        tasks
            .cancel(&ctx, task_id)
            .await
            .map(|_| ())
            .map_err(guest_task_error)
    }

    #[instrument(skip(self, payload), fields(from = %from, to = %to, msg_type = %message_type))]
    async fn ask(
        &self,
        from: &str,
        to: &str,
        message_type: &str,
        payload: Vec<u8>,
        timeout_ms: u64,
    ) -> Result<Vec<u8>, GuestSendError> {
        // Build request message with req- prefix (ActorRef::ask will also add req- if missing)
        let request_id = format!("req-{}", ulid::Ulid::new());

        let timeout = if timeout_ms == 0 {
            std::time::Duration::from_secs(5)
        } else {
            std::time::Duration::from_millis(timeout_ms)
        };

        debug!(
            message_id = %request_id,
            sender_id = %from,
            recipient_id = %to,
            msg_type = %message_type,
            timeout_ms = timeout_ms,
            "WASM ask: sending request via ActorRegistry"
        );

        // Route through ActorRegistry::ask so virtual actors are reactivated if passivated.
        // The registry owns virtual actor activation — do NOT bypass it via actor_service.
        let ctx = self.request_context_from_sender_actor(from)?;

        use plexspaces_actor::ActorRegistry;

        let registry: Arc<ActorRegistry> = self
            .service_locator
            .actor_registry()
            .await
            .ok_or_else(|| "ActorRegistry not found in ServiceLocator".to_string())?;
        // resolve_actor_id handles canonical, "type:name", and bare-type addressing.
        let to_id = registry.resolve_actor_id(&ctx, to).await?;

        let msg = Message {
            id: request_id.clone(),
            payload,
            sender_id: from.to_string(),
            receiver_id: to_id.to_string(),
            message_type: message_type.to_string(),
            ..Default::default()
        };

        ask_reply_payload(
            registry.ask(&ctx, &to_id, msg, timeout).await,
            &request_id,
            from,
            to,
        )
    }

    async fn spawn_actor(
        &self,
        from: &str,
        module_ref: &str,
        role: String,
        args: Vec<(String, String)>,
        actor_name: Option<String>,
    ) -> Result<String, String> {
        let actor_type = module_ref.to_string();
        let ctx = self.request_context_from_sender_actor(from)?;
        let args_map: std::collections::HashMap<String, String> = args.into_iter().collect();
        use plexspaces_proto::actor::v1::{ActorSpawnSpec, ActorVisibility};
        use plexspaces_proto::common::v1::ActorIdentity;
        let spec = ActorSpawnSpec {
            identity: Some(ActorIdentity {
                name: actor_name.unwrap_or_else(|| ulid::Ulid::new().to_string()),
                actor_type,
            }),
            role,
            namespace: String::new(),
            tenant_id: String::new(),
            visibility: ActorVisibility::ActorVisibilityPublic as i32,
            behavior_kind: String::new(),
            args: args_map,
            facets: vec![],
            config: None,
            labels: std::collections::HashMap::new(),
            ..Default::default()
        };
        let spawned_id = self
            .actor_service
            .spawn_actor(&ctx, &spec)
            .await
            .map_err(|e| format!("Failed to spawn actor: {}", e))?;

        Ok(spawned_id.id().to_string())
    }

    #[instrument(skip(self), fields(from = %from, actor_id = %actor_id))]
    async fn stop_actor(&self, from: &str, actor_id: &str, _timeout_ms: u64) -> Result<(), String> {
        use plexspaces_actor::{ActorFactory, ActorId, RequestContextExt};

        let ctx = self.request_context_from_sender_actor(from)?;

        let actor_id_typed = ActorId::from_canonical(actor_id)
            .map_err(|e| format!("Invalid canonical actor ID '{actor_id}': {e}"))?;
        // Stopping stays in the own namespace (the grant covers sends only), decided before the
        // factory looks the actor up, so any other namespace, a declared extra included, gets the
        // one fixed message whether or not the actor exists.
        if actor_id_typed.namespace() != ctx.namespace() {
            return Err(plexspaces_common::NAMESPACE_NOT_ALLOWED_MESSAGE.to_string());
        }
        let actor_factory: Arc<dyn ActorFactory> =
            self.service_locator
                .get_actor_factory()
                .await
                .ok_or_else(|| "ActorFactory not found in ServiceLocator".to_string())?;
        actor_factory
            .stop_actor(&ctx, &actor_id_typed)
            .await
            .map_err(|e| format!("Failed to stop actor: {}", e))?;
        Ok(())
    }

    async fn link_actor(
        &self,
        from: &str,
        actor_id: &str,
        linked_actor_id: &str,
    ) -> Result<(), String> {
        use plexspaces_actor::ActorRegistry;

        use plexspaces_actor::ActorId;

        let actor_registry: Arc<ActorRegistry> = self
            .service_locator
            .actor_registry()
            .await
            .ok_or_else(|| "ActorRegistry not found in ServiceLocator".to_string())?;

        let actor1_id = ActorId::from_canonical(actor_id)
            .map_err(|e| format!("Invalid canonical actor ID '{actor_id}': {e}"))?;
        let actor2_id = ActorId::from_canonical(linked_actor_id)
            .map_err(|e| format!("Invalid canonical linked actor ID '{linked_actor_id}': {e}"))?;

        let ctx = self.request_context_from_sender_actor(from)?;

        actor_registry
            .link(&ctx, &actor1_id, &actor2_id)
            .await
            .map_err(|e| format!("Failed to link actors: {}", e))?;

        Ok(())
    }

    async fn unlink_actor(
        &self,
        from: &str,
        actor_id: &str,
        linked_actor_id: &str,
    ) -> Result<(), String> {
        use plexspaces_actor::ActorRegistry;

        use plexspaces_actor::ActorId;

        let actor_registry: Arc<ActorRegistry> = self
            .service_locator
            .actor_registry()
            .await
            .ok_or_else(|| "ActorRegistry not found in ServiceLocator".to_string())?;

        let actor1_id = ActorId::from_canonical(actor_id)
            .map_err(|e| format!("Invalid canonical actor ID '{actor_id}': {e}"))?;
        let actor2_id = ActorId::from_canonical(linked_actor_id)
            .map_err(|e| format!("Invalid canonical linked actor ID '{linked_actor_id}': {e}"))?;

        let ctx = self.request_context_from_sender_actor(from)?;

        actor_registry
            .unlink(&ctx, &actor1_id, &actor2_id)
            .await
            .map_err(|e| format!("Failed to unlink actors: {}", e))?;

        Ok(())
    }

    async fn monitor_actor(&self, from: &str, actor_id: &str) -> Result<u64, String> {
        use plexspaces_actor::ActorId;
        use plexspaces_actor::ActorRegistry;

        let actor_registry: Arc<ActorRegistry> = self
            .service_locator
            .actor_registry()
            .await
            .ok_or_else(|| "ActorRegistry not found in ServiceLocator".to_string())?;

        let ctx = self.request_context_from_sender_actor(from)?;

        let target_id = ActorId::from_canonical(actor_id)
            .map_err(|e| format!("Invalid canonical actor ID '{actor_id}': {e}"))?;
        let monitor_id = ActorId::from_canonical(from)
            .map_err(|e| format!("Invalid canonical monitor actor ID '{from}': {e}"))?;

        let monitor_ref = actor_registry
            .monitor(&ctx, &target_id, &monitor_id)
            .await
            .map_err(|e| format!("Failed to monitor actor: {}", e))?;

        let monitor_ref_u64 = self
            .next_monitor_ref
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        {
            let mut monitor_refs = self.monitor_refs.write().await;
            monitor_refs.insert(
                (from.to_string(), monitor_ref_u64),
                (actor_id.to_string(), monitor_ref),
            );
        }

        Ok(monitor_ref_u64)
    }

    async fn demonitor_actor(&self, from: &str, monitor_ref: u64) -> Result<(), String> {
        use plexspaces_actor::ActorRegistry;

        use plexspaces_actor::ActorId;

        // Look up the monitored actor and the monitor_ref_string from our mapping
        let monitor_info = {
            let monitor_refs = self.monitor_refs.read().await;
            monitor_refs.get(&(from.to_string(), monitor_ref)).cloned()
        };

        if let Some((actor_id, monitor_ref_string)) = monitor_info {
            let actor_id = actor_id.as_str();
            let actor_registry: Arc<ActorRegistry> = self
                .service_locator
                .actor_registry()
                .await
                .ok_or_else(|| "ActorRegistry not found in ServiceLocator".to_string())?;

            let ctx = self.request_context_from_sender_actor(from)?;

            let target_id = ActorId::from_canonical(actor_id)
                .map_err(|e| format!("Invalid canonical actor ID '{actor_id}': {e}"))?;
            let monitor_id = ActorId::from_canonical(from)
                .map_err(|e| format!("Invalid canonical monitor actor ID '{from}': {e}"))?;

            actor_registry
                .demonitor(&ctx, &target_id, &monitor_id, &monitor_ref_string)
                .await
                .map_err(|e| format!("Failed to demonitor actor: {}", e))?;

            // Dropped only once the peer cancelled it, so a failed call can be retried.
            self.monitor_refs
                .write()
                .await
                .remove(&(from.to_string(), monitor_ref));
            Ok(())
        } else {
            Err(format!("Monitor reference {} not found", monitor_ref))
        }
    }

    async fn forget_actor_monitors(&self, from: &str) {
        self.monitor_refs
            .write()
            .await
            .retain(|(watcher, _), _| watcher != from);
    }

    async fn create_shard_group(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        req: CreateShardGroupRequest,
    ) -> Result<CreateShardGroupResponse, String> {
        self.actor_service
            .create_shard_group(ctx, req)
            .await
            .map_err(|e| operation_failure_text("CreateShardGroup", e.as_ref()))
    }

    async fn bulk_update_shard_group(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        req: BulkUpdateShardGroupRequest,
    ) -> Result<BulkUpdateShardGroupResponse, String> {
        self.actor_service
            .bulk_update_shard_group(ctx, req)
            .await
            .map_err(|e| operation_failure_text("BulkUpdateShardGroup", e.as_ref()))
    }

    async fn map_shard_group(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        req: MapShardGroupRequest,
    ) -> Result<MapShardGroupResponse, String> {
        self.actor_service
            .map_shard_group(ctx, req)
            .await
            .map_err(|e| operation_failure_text("MapShardGroup", e.as_ref()))
    }

    async fn scatter_gather(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        req: ScatterGatherRequest,
    ) -> Result<ScatterGatherResponse, String> {
        self.actor_service
            .scatter_gather(ctx, req)
            .await
            .map_err(|e| operation_failure_text("ScatterGather", e.as_ref()))
    }

    async fn broadcast_shard_group(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        req: BroadcastShardGroupRequest,
    ) -> Result<BroadcastShardGroupResponse, String> {
        self.actor_service
            .broadcast_shard_group(ctx, req)
            .await
            .map_err(|e| operation_failure_text("BroadcastShardGroup", e.as_ref()))
    }

    async fn reduce_shard_group(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        req: ReduceShardGroupRequest,
    ) -> Result<ReduceShardGroupResponse, String> {
        self.actor_service
            .reduce_shard_group(ctx, req)
            .await
            .map_err(|e| operation_failure_text("ReduceShardGroup", e.as_ref()))
    }

    async fn all_reduce_shard_group(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        req: AllReduceShardGroupRequest,
    ) -> Result<AllReduceShardGroupResponse, String> {
        self.actor_service
            .all_reduce_shard_group(ctx, req)
            .await
            .map_err(|e| operation_failure_text("AllReduceShardGroup", e.as_ref()))
    }

    async fn barrier_shard_group(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        req: BarrierShardGroupRequest,
    ) -> Result<BarrierShardGroupResponse, String> {
        self.actor_service
            .barrier_shard_group(ctx, req)
            .await
            .map_err(|e| operation_failure_text("BarrierShardGroup", e.as_ref()))
    }

    async fn spawn_actors(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        req: SpawnActorsRequest,
    ) -> Result<SpawnActorsResponse, String> {
        self.actor_service
            .spawn_actors(ctx, req)
            .await
            .map_err(|e| operation_failure_text("SpawnActors", e.as_ref()))
    }

    async fn merge_application_metrics(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        application_id: &str,
        metrics: ApplicationMetrics,
    ) -> Result<ApplicationMetrics, String> {
        let manager = self
            .service_locator
            .application_manager()
            .await
            .ok_or_else(|| "ApplicationManager not found in ServiceLocator".to_string())?;
        manager
            .merge_application_metrics(ctx, application_id, metrics)
            .await?;
        manager
            .get_application_metrics(ctx, application_id)
            .await
            .ok_or_else(|| format!("Application '{}' metrics not found", application_id))
    }

    async fn get_application_metrics(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        application_id: &str,
        target_node: &str,
    ) -> Result<ApplicationMetrics, String> {
        // Locating (local, direct or by node scan) is the status lookup; metrics ride on the info.
        let (info, _address) = self
            .get_application_status(ctx, application_id, target_node)
            .await?;
        info.metrics
            .ok_or_else(|| format!("Application '{}' metrics not found", application_id))
    }

    async fn get_application_status(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        application_id: &str,
        target_node: &str,
    ) -> Result<(ApplicationInfo, String), String> {
        let local_node_id = self.local_node_id().await?;
        let resolved = self.resolve_or_refuse(ctx, target_node).await?;
        let target_is_address = plexspaces_actor::looks_like_node_address(target_node);
        let (resolved_node_id, resolved_node_address) = resolved.clone().unwrap_or_else(|| {
            (
                target_node.to_string(),
                Self::normalize_node_address(target_node),
            )
        });

        if resolved_node_id == local_node_id {
            let manager = self
                .service_locator
                .application_manager()
                .await
                .ok_or_else(|| "ApplicationManager not found in ServiceLocator".to_string())?;
            let info = manager
                .get_application_info(ctx, application_id)
                .await
                .ok_or_else(|| format!("Application '{}' not found", application_id))?;
            return Ok((info, resolved_node_address));
        }

        if let Ok((info, response_node_id, response_node_address)) = self
            .fetch_remote_application_status(ctx, application_id, &resolved_node_address)
            .await
        {
            if target_is_address || response_node_id == target_node {
                return Ok((info, response_node_address));
            }
        }

        for (candidate_id, candidate_address) in self.known_node_endpoints(ctx).await? {
            let result = self
                .fetch_remote_application_status(ctx, application_id, &candidate_address)
                .await;
            if let Ok((info, response_node_id, response_node_address)) = result {
                if target_is_address
                    || response_node_id == target_node
                    || candidate_id == target_node
                    || canonical_node_address_key(&response_node_address)
                        == canonical_node_address_key(target_node)
                {
                    return Ok((info, response_node_address));
                }
            }
        }

        Err(format!("Node not found: {}", target_node))
    }
}

/// The text a guest sees for a task error: backend and store detail (driver messages, paths)
/// stays in the node's logs.
fn guest_task_error(error: plexspaces_common::task_service::TaskServiceError) -> String {
    use plexspaces_common::task_service::TaskServiceError as E;
    match error {
        E::Backend(detail) | E::StoreUnavailable(detail) => {
            tracing::warn!(error = %detail, "guest task call failed");
            "background tasks are temporarily unavailable".to_string()
        }
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::ActorServiceMessageSender;
    use async_trait::async_trait;
    use plexspaces_actor::{
        ActorId, ActorRegistry, ActorRegistryError, ActorService as ActorServiceTrait,
    };
    use plexspaces_common::{AppGrant, RequestContextExt};
    use plexspaces_proto::common::v1::Message;
    use plexspaces_proto::node::v1::NodeRegistration;
    use plexspaces_wasm_runtime::GuestMessageSender;
    use std::sync::Arc;

    struct RecordingActorService {
        reply_payload: Vec<u8>,
        sent_messages: Arc<tokio::sync::Mutex<Vec<(String, String)>>>,
    }

    #[async_trait]
    impl ActorServiceTrait for RecordingActorService {
        async fn spawn_actor(
            &self,
            _ctx: &plexspaces_actor::RequestContext,
            _spec: &plexspaces_proto::actor::v1::ActorSpawnSpec,
        ) -> Result<plexspaces_actor::SpawnedActorRef, Box<dyn std::error::Error + Send + Sync>>
        {
            Err("not needed for this test".into())
        }

        async fn send(
            &self,
            _ctx: &plexspaces_actor::RequestContext,
            actor_id: &str,
            message: Message,
        ) -> Result<String, plexspaces_actor::actor_context::ActorSendError> {
            let mut sent = self.sent_messages.lock().await;
            sent.push((actor_id.to_string(), message.message_type.clone()));
            Ok("ok".to_string())
        }

        async fn send_and_wait(
            &self,
            _ctx: &plexspaces_actor::RequestContext,
            actor_id: &str,
            _message: Message,
            _timeout: Option<std::time::Duration>,
        ) -> Result<Message, Box<dyn std::error::Error + Send + Sync>> {
            Ok(Message {
                id: "res-1".to_string(),
                sender_id: actor_id.to_string(),
                payload: self.reply_payload.clone(),
                ..Default::default()
            })
        }
    }

    #[test]
    fn node_endpoint_helpers_normalize_and_match_registrations() {
        let registrations = vec![
            NodeRegistration {
                node_id: "test-node-8093".to_string(),
                node_address: "http://0.0.0.0:8093".to_string(),
                ..Default::default()
            },
            NodeRegistration {
                node_id: "test-node-8091".to_string(),
                node_address: "http://localhost:8091".to_string(),
                ..Default::default()
            },
        ];

        let by_id = plexspaces_actor::matching_node_registration("test-node-8093", &registrations)
            .expect("node id should resolve");
        assert_eq!(by_id.node_address, "http://0.0.0.0:8093");

        let by_address =
            plexspaces_actor::matching_node_registration("http://localhost:8093", &registrations)
                .expect("canonical address should resolve");
        assert_eq!(by_address.node_id, "test-node-8093");
        assert_eq!(
            ActorServiceMessageSender::normalize_node_address("http://0.0.0.0:8093"),
            "http://localhost:8093"
        );
        assert_eq!(
            ActorServiceMessageSender::normalize_node_address("127.0.0.1:8094"),
            "http://localhost:8094"
        );
    }

    /// send_message must route through ActorRegistry::tell so that passivated virtual
    /// actors are reactivated. A passivated sender still needs scoped registry metadata
    /// so the host bridge can rebuild the RequestContext used for routing.
    #[tokio::test]
    async fn send_message_routes_via_registry_for_passivated_virtual_sender() {
        let sent = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let actor_service = Arc::new(RecordingActorService {
            reply_payload: vec![],
            sent_messages: sent.clone(),
        });
        let service_locator = Arc::new(plexspaces_services::ServiceLocatorImpl::new());
        let sender_id =
            ActorId::from_canonical("health_monitor//miniclaw_wasm::go-miniclaw@test-node-8091")
                .expect("sender actor id should be valid");
        let sender_ctx = plexspaces_actor::RequestContext::new_without_auth(
            "tenant-go".to_string(),
            sender_id.namespace().to_string(),
        );
        // ActorRegistry with local node test-node-8091. The target is on test-node-8093
        // (remote), so tell routes through actor_service.send.
        let actor_registry = Arc::new(ActorRegistry::new(
            "test-node-8091".to_string(),
            plexspaces_actor::in_memory_object_registry().await,
            Arc::new(plexspaces_actor::NoMetricScopes),
        ));
        let virtual_actor_manager = Arc::new(plexspaces_actor::VirtualActorManager::new(
            actor_registry.clone(),
            Arc::new(plexspaces_common::ManualClock::new()),
        ));
        actor_registry
            .set_actor_service(actor_service.clone())
            .await;
        actor_registry
            .set_virtual_actor_manager(virtual_actor_manager.clone())
            .await;
        service_locator
            .register_actor_registry(actor_registry.clone())
            .await;
        virtual_actor_manager
            .register_virtual_actor_definition(
                plexspaces_test_utils::actors::virtual_actor_type_spec(
                    &sender_id.actor_type().to_string(),
                    &sender_ctx.namespace().to_string(),
                    &sender_ctx.tenant_id().to_string(),
                    vec![plexspaces_test_utils::actors::proto_facet(
                        "virtual_actor",
                        &[("activation_strategy", "lazy")],
                    )],
                ),
            )
            .await
            .expect("virtual actor type registration should succeed");

        let wasm_sender = ActorServiceMessageSender::new(
            actor_service,
            service_locator,
            sender_ctx.tenant_id().to_string(),
            AppGrant::default(),
        );

        // The sender has only passivated virtual-actor metadata, not a live sender.
        let result = plexspaces_wasm_runtime::GuestMessageSender::send_message(
            &wasm_sender,
            &sender_id.to_string(),
            "worker//miniclaw_wasm::go-miniclaw@test-node-8093",
            "tick",
            b"{}",
        )
        .await;

        assert!(result.is_ok(), "send_message failed: {:?}", result);
        let msgs = sent.lock().await;
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].1, "tick");
    }

    type Failure = Box<dyn std::error::Error + Send + Sync>;

    /// A registry that knows `known` (by id or address) and counts the cluster listings.
    struct KnownNodes {
        known: Vec<NodeRegistration>,
        listings: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl plexspaces_actor::NodeRegistryTrait for KnownNodes {
        async fn lookup_node(
            &self,
            _: &plexspaces_actor::RequestContext,
            target: &str,
        ) -> Result<Option<NodeRegistration>, Failure> {
            Ok(self
                .known
                .iter()
                .find(|n| n.node_id == target || n.node_address == target)
                .cloned())
        }
        async fn register_node(
            &self,
            _: &plexspaces_actor::RequestContext,
            _: NodeRegistration,
        ) -> Result<(), Failure> {
            Ok(())
        }
        async fn unregister_node(
            &self,
            _: &plexspaces_actor::RequestContext,
            _: &str,
        ) -> Result<(), Failure> {
            Ok(())
        }
        async fn list_nodes(
            &self,
            _: &plexspaces_actor::RequestContext,
            _: Option<&str>,
            _: u32,
            _: &str,
        ) -> Result<(Vec<NodeRegistration>, String), Failure> {
            self.listings
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok((self.known.clone(), String::new()))
        }
        async fn send_heartbeat(
            &self,
            _: &plexspaces_actor::RequestContext,
            _: &str,
            _: Option<plexspaces_proto::node::v1::NodeCapacity>,
        ) -> Result<(), Failure> {
            Ok(())
        }
        async fn kickoff_seed_reconcile_ping(&self, _: String, _: String) -> Result<(), Failure> {
            Ok(())
        }
        fn start_gossip_protocol(&self) {}
        async fn stop_gossip_protocol(&self) {}
        fn is_gossip_running(&self) -> bool {
            false
        }
        async fn cache_stats(&self) -> (usize, usize, std::time::Duration) {
            (0, 0, std::time::Duration::ZERO)
        }
    }

    async fn sender_over(
        known: Vec<NodeRegistration>,
    ) -> (ActorServiceMessageSender, Arc<KnownNodes>) {
        let registry = Arc::new(KnownNodes {
            known,
            listings: Default::default(),
        });
        let locator = Arc::new(plexspaces_services::ServiceLocatorImpl::new());
        locator.register_node_registry(registry.clone()).await;
        let actor_service = Arc::new(RecordingActorService {
            reply_payload: vec![],
            sent_messages: Arc::new(tokio::sync::Mutex::new(Vec::new())),
        });
        (
            ActorServiceMessageSender::new(
                actor_service,
                locator,
                "tenant-a".to_string(),
                AppGrant::default(),
            ),
            registry,
        )
    }

    fn registered(
        id: &str,
        address: &str,
        role: plexspaces_proto::node::v1::NodeRole,
    ) -> NodeRegistration {
        NodeRegistration {
            node_id: id.to_string(),
            node_address: address.to_string(),
            node_role: role as i32,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_tenant_target_must_be_a_registered_full_node_and_is_never_listed_or_dialed() {
        use plexspaces_proto::node::v1::NodeRole;
        let (sender, registry) = sender_over(vec![
            registered("full-1", "http://10.0.0.5:8091", NodeRole::NodeRoleFull),
            registered(
                "thin:tenant-b:c1",
                "ws://thin:tenant-b:c1",
                NodeRole::NodeRoleThin,
            ),
        ])
        .await;
        let tenant =
            plexspaces_actor::RequestContext::new_without_auth("tenant-a".into(), "ns".into());

        let by_id = sender
            .resolve_node_endpoint(&tenant, "full-1")
            .await
            .unwrap();
        let by_address = sender
            .resolve_node_endpoint(&tenant, "http://10.0.0.5:8091")
            .await
            .unwrap();
        assert_eq!(by_id.0, "full-1");
        assert_eq!(by_address.0, "full-1");

        for refused in [
            "http://169.254.169.254:80",
            "10.9.9.9:8091",
            "missing",
            "thin:tenant-b:c1",
        ] {
            let error = sender
                .resolve_node_endpoint(&tenant, refused)
                .await
                .unwrap_err();
            assert!(error.contains("Node not found"), "{refused}: {error}");
            assert_eq!(
                sender
                    .resolve_or_refuse(&tenant, refused)
                    .await
                    .unwrap_err(),
                error,
                "{refused} is refused"
            );
        }
        assert!(sender
            .known_node_endpoints(&tenant)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            registry.listings.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "no listing"
        );
    }

    const CALLER: &str = "caller//worker::own@n1";
    const DENIED: &str = plexspaces_common::NAMESPACE_NOT_ALLOWED_MESSAGE;

    /// A sender of tenant `t1` whose application declared the extra namespace `extra`, a
    /// registry on node `n1` and the recording transport (targets on `n2` are remote).
    async fn granted_sender() -> (
        ActorServiceMessageSender,
        Arc<tokio::sync::Mutex<Vec<(String, String)>>>,
    ) {
        let sent = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let actor_service = Arc::new(RecordingActorService {
            reply_payload: b"pong".to_vec(),
            sent_messages: sent.clone(),
        });
        let locator = Arc::new(plexspaces_services::ServiceLocatorImpl::new());
        let registry = Arc::new(ActorRegistry::new(
            "n1".to_string(),
            plexspaces_actor::in_memory_object_registry().await,
            Arc::new(plexspaces_actor::NoMetricScopes),
        ));
        registry.set_actor_service(actor_service.clone()).await;
        locator.register_actor_registry(registry).await;
        let grant = AppGrant {
            allowed_namespaces: vec!["extra".to_string()],
            ..Default::default()
        };
        (
            ActorServiceMessageSender::new(actor_service, locator, "t1".to_string(), grant),
            sent,
        )
    }

    #[tokio::test]
    async fn the_host_context_is_the_deployed_code_context_of_the_calling_actor() {
        use plexspaces_actor::RequestContextExt;
        let (sender, _sent) = granted_sender().await;
        let ctx = sender.request_context_from_sender_actor(CALLER).unwrap();
        assert!(ctx.is_restricted());
        assert_eq!((ctx.tenant_id(), ctx.namespace()), ("t1", "own"));
        assert!(ctx.authorize_namespace("own").is_ok());
        assert!(ctx.authorize_namespace("extra").is_ok());
        assert!(matches!(
            ctx.authorize_namespace("other"),
            Err(plexspaces_common::RequestContextError::NamespaceNotAllowed)
        ));
    }

    #[tokio::test]
    async fn send_and_ask_reach_the_own_namespace_and_the_extras_only() {
        let (sender, sent) = granted_sender().await;
        for namespace in ["own", "extra"] {
            let target = format!("peer//worker::{namespace}@n2");
            sender
                .send_message(CALLER, &target, "tick", b"{}")
                .await
                .unwrap();
            let reply = sender
                .ask(CALLER, &target, "ping", vec![], 1000)
                .await
                .unwrap();
            assert_eq!(reply, b"pong");
        }
        assert_eq!(sent.lock().await.len(), 2, "both tells were transported");

        let foreign = "peer//worker::other@n2";
        assert_eq!(
            sender
                .send_message(CALLER, foreign, "tick", b"{}")
                .await
                .unwrap_err()
                .message,
            DENIED
        );
        let ask_error = sender
            .ask(CALLER, foreign, "ping", vec![], 1000)
            .await
            .unwrap_err();
        assert!(ask_error.message.ends_with(DENIED), "{ask_error}");
        assert_eq!(
            sent.lock().await.len(),
            2,
            "nothing was forwarded for the foreign namespace"
        );
    }

    #[tokio::test]
    async fn link_monitor_and_stop_refuse_a_foreign_namespace_with_the_one_fixed_message() {
        let (sender, _sent) = granted_sender().await;
        let foreign = "peer//worker::other@n2";

        let link = sender
            .link_actor(CALLER, CALLER, foreign)
            .await
            .unwrap_err();
        assert!(link.ends_with(DENIED), "{link}");
        let unlink = sender
            .unlink_actor(CALLER, CALLER, foreign)
            .await
            .unwrap_err();
        assert!(unlink.ends_with(DENIED), "{unlink}");
        let monitor = sender.monitor_actor(CALLER, foreign).await.unwrap_err();
        assert!(monitor.ends_with(DENIED), "{monitor}");
        // A declared extra namespace covers sends only: links and monitors stay in the own one.
        let extra = "peer//worker::extra@n2";
        let link = sender.link_actor(CALLER, CALLER, extra).await.unwrap_err();
        assert!(link.contains("own namespace"), "{link}");
        let monitor = sender.monitor_actor(CALLER, extra).await.unwrap_err();
        assert!(monitor.contains("own namespace"), "{monitor}");
        // No factory is registered: only the grant check can produce this message, and it
        // runs for an existing and a missing actor alike.
        assert_eq!(
            sender.stop_actor(CALLER, foreign, 0).await.unwrap_err(),
            DENIED
        );
        assert_eq!(
            sender
                .stop_actor(CALLER, "gone//worker::other@n1", 0)
                .await
                .unwrap_err(),
            DENIED
        );
        // A declared extra namespace covers sends, not stops.
        assert_eq!(
            sender
                .stop_actor(CALLER, "peer//worker::extra@n1", 0)
                .await
                .unwrap_err(),
            DENIED
        );
        let own = sender
            .stop_actor(CALLER, "peer//worker::own@n1", 0)
            .await
            .unwrap_err();
        assert!(own.contains("ActorFactory not found"), "{own}");
    }

    /// Transport whose peers hand out the fixed monitor references `alpha`, `beta`, ... and whose
    /// demonitor fails while `fail_demonitor` is set.
    #[derive(Default)]
    struct MonitorTransport {
        issued: std::sync::atomic::AtomicUsize,
        fail_demonitor: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl ActorServiceTrait for MonitorTransport {
        async fn spawn_actor(
            &self,
            _: &plexspaces_actor::RequestContext,
            _: &plexspaces_proto::actor::v1::ActorSpawnSpec,
        ) -> Result<plexspaces_actor::SpawnedActorRef, Failure> {
            Err("not needed".into())
        }

        async fn send(
            &self,
            _: &plexspaces_actor::RequestContext,
            _: &str,
            _: Message,
        ) -> Result<String, plexspaces_actor::actor_context::ActorSendError> {
            Ok(String::new())
        }

        async fn send_and_wait(
            &self,
            _: &plexspaces_actor::RequestContext,
            _: &str,
            message: Message,
            _: Option<std::time::Duration>,
        ) -> Result<Message, Failure> {
            Ok(message)
        }

        async fn monitor_actor(
            &self,
            _: &plexspaces_actor::RequestContext,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<String, Failure> {
            let index = self
                .issued
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(["alpha", "beta", "gamma"][index].to_string())
        }

        async fn demonitor_actor(
            &self,
            _: &plexspaces_actor::RequestContext,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), Failure> {
            if self
                .fail_demonitor
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err("the peer is unreachable".into());
            }
            Ok(())
        }
    }

    const OTHER_CALLER: &str = "second//worker::own@n1";

    /// Sender of a registered local watcher: a remote monitor is only accepted for one.
    struct WatcherSender;

    #[async_trait]
    impl plexspaces_actor::MessageSender for WatcherSender {
        async fn tell(
            &self,
            _: &plexspaces_actor::RequestContext,
            _: Message,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            Ok(())
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    async fn monitor_fixture() -> (Arc<MonitorTransport>, ActorServiceMessageSender) {
        let transport = Arc::new(MonitorTransport::default());
        let locator = Arc::new(plexspaces_services::ServiceLocatorImpl::new());
        let registry = Arc::new(ActorRegistry::new(
            "n1".to_string(),
            plexspaces_actor::in_memory_object_registry().await,
            Arc::new(plexspaces_actor::NoMetricScopes),
        ));
        registry.set_actor_service(transport.clone()).await;
        registry
            .set_local_listen_addr("127.0.0.1:1".to_string())
            .await;
        for watcher in [CALLER, OTHER_CALLER] {
            let id = ActorId::from_canonical(watcher).unwrap();
            let ctx = plexspaces_actor::RequestContext::new_without_auth(
                "t1".to_string(),
                id.namespace().to_string(),
            );
            registry
                .register_actor(
                    &ctx,
                    plexspaces_actor::ActorRegistrationParams {
                        actor_id: id,
                        sender: Arc::new(WatcherSender),
                        actor_type: "worker".to_string(),
                        config: None,
                        instance: None,
                        behavior_kind: None,
                    },
                )
                .await
                .unwrap();
        }
        locator.register_actor_registry(registry).await;
        let sender = ActorServiceMessageSender::new(
            transport.clone(),
            locator,
            "t1".to_string(),
            AppGrant::default(),
        );
        (transport, sender)
    }

    #[tokio::test]
    async fn monitor_references_count_up_and_survive_a_failed_demonitor() {
        use std::sync::atomic::Ordering;
        let (transport, sender) = monitor_fixture().await;
        let (first, second) = ("peer//worker::own@n2", "other//worker::own@n2");

        assert_eq!(sender.monitor_actor(CALLER, first).await.unwrap(), 1);
        assert_eq!(sender.monitor_actor(CALLER, second).await.unwrap(), 2);

        transport.fail_demonitor.store(true, Ordering::SeqCst);
        let failed = sender.demonitor_actor(CALLER, 1).await.unwrap_err();
        assert!(
            failed.starts_with("Failed to demonitor actor: "),
            "{failed}"
        );
        transport.fail_demonitor.store(false, Ordering::SeqCst);
        sender
            .demonitor_actor(CALLER, 1)
            .await
            .expect("the reference outlived the failed call");
        assert_eq!(
            sender.demonitor_actor(CALLER, 1).await.unwrap_err(),
            "Monitor reference 1 not found",
            "cancelled once"
        );
    }

    #[tokio::test]
    async fn monitor_references_are_unique_across_actors_and_owned_by_their_watcher() {
        let (_transport, sender) = monitor_fixture().await;
        let target = "peer//worker::own@n2";

        let mine = sender.monitor_actor(CALLER, target).await.unwrap();
        let theirs = sender.monitor_actor(OTHER_CALLER, target).await.unwrap();

        assert_ne!(mine, theirs);
        assert_eq!(
            sender
                .demonitor_actor(OTHER_CALLER, mine)
                .await
                .unwrap_err(),
            format!("Monitor reference {mine} not found"),
            "a reference belongs to the actor that set the monitor"
        );
        sender.demonitor_actor(CALLER, mine).await.unwrap();
        sender.demonitor_actor(OTHER_CALLER, theirs).await.unwrap();
    }

    #[tokio::test]
    async fn a_stopped_actor_loses_its_monitor_references_and_others_keep_theirs() {
        let (_transport, sender) = monitor_fixture().await;
        let target = "peer//worker::own@n2";
        let stopped = sender.monitor_actor(CALLER, target).await.unwrap();
        let kept = sender.monitor_actor(OTHER_CALLER, target).await.unwrap();

        sender.forget_actor_monitors(CALLER).await;

        assert_eq!(
            sender.demonitor_actor(CALLER, stopped).await.unwrap_err(),
            format!("Monitor reference {stopped} not found")
        );
        sender
            .demonitor_actor(OTHER_CALLER, kept)
            .await
            .expect("another actor is unaffected");
    }

    #[test]
    fn a_status_failure_shows_the_guest_only_code_name_and_message() {
        let mut metadata = tonic::metadata::MetadataMap::new();
        metadata.insert("x-internal-trace", "abc".parse().unwrap());
        let status = tonic::Status::with_details_and_metadata(
            tonic::Code::InvalidArgument,
            "group size must be positive",
            b"secret-detail".to_vec().into(),
            metadata,
        );
        let boxed: Box<dyn std::error::Error + Send + Sync> = Box::new(status);

        let text = super::operation_failure_text("CreateShardGroup", boxed.as_ref());

        assert_eq!(
            text,
            "CreateShardGroup failed: InvalidArgument: group size must be positive"
        );
    }

    #[test]
    fn a_failure_that_is_not_a_status_keeps_its_text() {
        let boxed: Box<dyn std::error::Error + Send + Sync> = "not implemented".into();

        let text = super::operation_failure_text("SpawnActors", boxed.as_ref());

        assert_eq!(text, "SpawnActors failed: not implemented");
    }

    #[test]
    fn test_mailbox_full_maps_to_resource_exhausted() {
        let err = ActorRegistryError::MailboxFull {
            depth: 10,
            capacity: 10,
            retry_after_ms: 100,
        };
        let mapped = super::tell_failure_text(err);
        assert!(mapped.contains("RESOURCE_EXHAUSTED"), "mapped: {}", mapped);
        assert!(mapped.contains("100"), "should include retry_after_ms");
        let other = super::tell_failure_text(ActorRegistryError::Timeout);
        assert!(!other.contains("RESOURCE_EXHAUSTED"), "mapped: {other}");
    }

    #[test]
    fn registry_errors_are_classified_by_variant_not_by_text() {
        use plexspaces_wasm_runtime::SendErrorKind::*;
        let kind = |e: ActorRegistryError| super::tell_failure(e).kind;
        assert_eq!(
            kind(ActorRegistryError::MailboxFull {
                depth: 1,
                capacity: 1,
                retry_after_ms: 5
            }),
            ResourceExhausted
        );
        assert_eq!(
            kind(ActorRegistryError::TooManyAsksInFlight),
            ResourceExhausted
        );
        assert_eq!(kind(ActorRegistryError::Timeout), Timeout);
        assert_eq!(
            kind(ActorRegistryError::ActorNotFound("a//b::c@d".into())),
            ActorNotFound
        );
        // An actor whose id contains "timeout" or "not found" is still just a failed send.
        assert_eq!(
            kind(ActorRegistryError::SendFailed(
                "timeout-worker not found".into()
            )),
            Internal
        );
    }

    #[test]
    fn a_missed_reply_deadline_reaches_the_guest_as_timeout() {
        // Its Display ("Timed out waiting for reply") never matched the old text search.
        let err =
            super::ask_reply_payload(Err(ActorRegistryError::Timeout), "r", "a", "b").unwrap_err();
        assert_eq!(err.kind, plexspaces_wasm_runtime::SendErrorKind::Timeout);
        assert!(err.message.starts_with("Ask failed"), "{}", err.message);
    }
}
