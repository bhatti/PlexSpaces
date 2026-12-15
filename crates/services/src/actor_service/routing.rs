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

//! Actor ID resolution and message routing logic for ActorServiceImpl.

use std::sync::Arc;
use std::time::Duration;
use tonic::Status;

use super::ActorServiceImpl;
use plexspaces_actor::grpc_request_context::authorize;
use plexspaces_actor::{
    ActorId, ActorRegistry, RequestContext, RequestContextExt,
    ServiceLocator as ServiceLocatorTrait,
};
use plexspaces_proto::actor::v1::{AskReplyRequest, SendMessageRequest};
use plexspaces_proto::common::v1::Message;

/// The actor a remote delivery addresses and the context it is sent under.
pub(super) struct RemoteTarget<'a> {
    pub(super) ctx: &'a RequestContext,
    pub(super) node_id: &'a str,
    pub(super) target_id: &'a ActorId,
}

/// What the peer answered when a hop failed: its gRPC code, kept as the local-only `source` of
/// the hop status (a `source` is never serialized, so no caller of a public RPC sees it).
#[derive(Debug)]
struct PeerCode(tonic::Code);

impl std::fmt::Display for PeerCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "peer answered {:?}", self.0)
    }
}

impl std::error::Error for PeerCode {}

/// The code the peer answered with when `status` is a failed hop, `None` for any other status.
pub(super) fn peer_code(status: &Status) -> Option<tonic::Code> {
    std::error::Error::source(status)?.downcast_ref::<PeerCode>().map(|c| c.0)
}

/// The status of a failed hop to the target's node: the fixed text of
/// `ActorRegistry::remote_hop_error` for every caller, never the transport text (a node-existence
/// oracle). The code is always `INTERNAL`, also when the peer itself refused the call: a peer's
/// code or text could carry remote detail, so neither is passed on to a public RPC.
///
/// Design decision: the peer's code is kept as the status's local-only source ([`PeerCode`]) for
/// `ActorService::send`, whose callers (the reminder dispatcher) are in-process and need the
/// kind to retire a reminder of a removed actor. Rejected: a typed field on the wire (visible to
/// tenant-facing clients, weakening the probe protection) and passing the code on (the probe).
fn remote_hop_status(
    target: &RemoteTarget<'_>,
    op: &str,
    error: impl std::fmt::Display,
    peer: Option<tonic::Code>,
) -> Status {
    // `format_args!` renders only when the debug log is enabled.
    let error = ActorRegistry::remote_hop_error(
        target.target_id,
        format_args!("Remote {} to '{}' failed: {}", op, target.node_id, error),
    );
    let mut status = Status::internal(error.to_string());
    if let Some(code) = peer {
        status.set_source(std::sync::Arc::new(PeerCode(code)));
    }
    status
}

pub(super) async fn remote_ask(
    transport: &dyn plexspaces_service_traits::ActorTransportClient,
    target: &RemoteTarget<'_>,
    message: Message,
    timeout: Option<std::time::Duration>,
) -> Result<Message, Status> {
    let node_id = target.node_id;
    // Decompose canonical ID into name + type + namespace for the gRPC API.
    // The receiving handler reconstructs the canonical ID via actor_name + actor_type + namespace.
    let timeout_duration = timeout.unwrap_or(std::time::Duration::from_secs(30));
    let timeout_proto = prost_types::Duration {
        seconds: timeout_duration.as_secs() as i64,
        nanos: timeout_duration.subsec_nanos() as i32,
    };
    let ask_req = AskReplyRequest {
        request_id: ulid::Ulid::new().to_string(),
        namespace: target.target_id.namespace().to_string(),
        actor_type: target.target_id.actor_type().to_string(),
        actor_name: target.target_id.name().to_string(),
        payload: message.payload,
        headers: message.headers,
        sender_id: message.sender_id,
        message_type: message.message_type,
        correlation_id: message.correlation_id,
        reply_to: message.reply_to,
        message_id: message.id,
        timeout: Some(timeout_proto),
        // Must be POST so the ask_reply handler passes payload through unchanged.
        // The default "" is treated as GET which would replace the payload with
        // serialized query_params (empty), discarding the actual message payload.
        http_method: "POST".to_string(),
        ..Default::default()
    };
    let mut req = tonic::Request::new(ask_req);
    plexspaces_actor::apply_request_context_to_grpc_metadata(target.ctx, req.metadata_mut());
    let resp = transport
        .ask_reply(node_id, req)
        .await
        .map_err(|e| {
            let code = e.code();
            remote_hop_status(target, "ask", e, Some(code))
        })?
        .into_inner();
    if !resp.success {
        return Err(remote_hop_status(target, "ask", resp.error_message, None));
    }
    Ok(plexspaces_proto::common::v1::Message {
        id: ulid::Ulid::new().to_string(),
        payload: resp.payload,
        headers: resp.headers,
        message_type: "reply".to_string(),
        ..Default::default()
    })
}

pub(super) async fn remote_send(
    transport: &dyn plexspaces_service_traits::ActorTransportClient,
    target: &RemoteTarget<'_>,
    message: Message,
) -> Result<(), Status> {
    let node_id = target.node_id;
    let send_req = SendMessageRequest {
        request_id: ulid::Ulid::new().to_string(),
        namespace: target.target_id.namespace().to_string(),
        actor_type: target.target_id.actor_type().to_string(),
        actor_name: target.target_id.name().to_string(),
        payload: message.payload,
        headers: message.headers,
        sender_id: message.sender_id,
        message_type: message.message_type,
        correlation_id: message.correlation_id,
        reply_to: message.reply_to,
        message_id: message.id,
        ..Default::default()
    };
    let mut req = tonic::Request::new(send_req);
    plexspaces_actor::apply_request_context_to_grpc_metadata(target.ctx, req.metadata_mut());
    transport
        .send_message(node_id, req)
        .await
        .map_err(|e| {
            let code = e.code();
            remote_hop_status(target, "send", e, Some(code))
        })?;
    Ok(())
}

impl ActorServiceImpl {
    /// Canonicalize receiver_id at the service boundary so actors always observe the
    /// resolved framework-owned actor id rather than a client alias such as `instance:type`.
    pub(crate) fn set_message_receiver_id(message: &mut Message, resolved_actor_id: &str) {
        message.receiver_id = resolved_actor_id.to_string();
    }

    /// Resolve a canonical actor id for bare-type virtual actor activation.
    ///
    /// Called only when no live instance was found via `resolve_actor_target` and the requested_actor_type
    /// is a bare type string (no colon). Generates a ULID instance name and primes the virtual actor.
    /// The `instance_name:actor_type` short form is handled upstream in `canonical_actor_id_from_client_target`.
    pub(crate) async fn resolve_target_actor_id_for_type_lookup(
        &self,
        ctx: &RequestContext,
        requested_actor_type: &str,
        discovered_actor_ids: &[ActorId],
    ) -> Result<String, Status> {
        let virtual_actor_manager = self
            .service_locator
            .virtual_actor_manager()
            .await
            .ok_or_else(|| Status::internal("VirtualActorManager not found in ServiceLocator"))?;

        for actor_id in discovered_actor_ids {
            if virtual_actor_manager.is_virtual(ctx, actor_id).await {
                return Ok(actor_id.to_string());
            }
        }

        // This function is called only with a bare actor_type (no colon) from resolve_actor_target.
        // The `instance:type` short form is handled upstream in canonical_actor_id_from_client_target.
        // Only bare type strings reach here; reject colon-format to enforce the single convention.
        if requested_actor_type.contains(':') {
            return Err(Status::invalid_argument(format!(
                "Actor address '{}' must use 'instance_name:actor_type' format or bare actor type. \
                 Did you mean '{}' with a specific instance name?",
                requested_actor_type,
                requested_actor_type
                    .split_once(':')
                    .map(|(a, b)| format!("{}:{}", b, a))
                    .unwrap_or_else(|| requested_actor_type.to_string()),
            )));
        }

        let actor_type = requested_actor_type;

        if let Some(target) = self
            .activate_bare_type(ctx, &virtual_actor_manager, actor_type)
            .await?
        {
            return Ok(target);
        }

        Err(Status::not_found(format!(
            "No actors found for type '{}' in tenant '{}', namespace '{}'",
            actor_type,
            ctx.tenant_id(),
            ctx.namespace()
        )))
    }

    /// Primes a fresh (ULID-named) instance of a registered virtual type, or the singleton of a
    /// named virtual actor definition; `None` when neither exists.
    async fn activate_bare_type(
        &self,
        ctx: &RequestContext,
        virtual_actor_manager: &plexspaces_actor::VirtualActorManager,
        actor_type: &str,
    ) -> Result<Option<String>, Status> {
        // Generate a ULID instance name for anonymous (bare-type) activation.
        let actor_name = ulid::Ulid::new().to_string();

        // Try registered virtual type first (most common hot path).
        if let Some(type_metadata) = virtual_actor_manager
            .get_virtual_actor_type(ctx, ctx.namespace(), actor_type)
            .await {
            let target_actor_id = self.build_canonical_actor_id(
                &actor_name,
                actor_type,
                type_metadata.namespace(),
                &self.local_node_id,
            )?;
            virtual_actor_manager
                .prime_instance_from_definition(ctx, &target_actor_id, &type_metadata)
                .await;
            return Ok(Some(target_actor_id.to_string()));
        }

        // Fallback: look up actor_type as a named virtual actor definition (e.g.
        // a WASM app registers a definition named "audit-log-test" whose real actor_type
        // is "audit_log_test_wasm").  The bare name is used as both the instance name and
        // the lookup key, producing a stable singleton-style canonical ID.
        let namespace = ctx.namespace().to_string();
        if let Some(def) = virtual_actor_manager.get_virtual_actor_definition(ctx, &namespace, actor_type).await {
            let real_actor_type = def.spec.identity.as_ref().map(|id| id.actor_type.as_str()).unwrap_or(actor_type);
            let target_actor_id = self.build_canonical_actor_id(
                actor_type,
                real_actor_type,
                &namespace,
                &self.local_node_id,
            )?;
            virtual_actor_manager
                .prime_instance_from_definition(ctx, &target_actor_id, &def)
                .await;
            return Ok(Some(target_actor_id.to_string()));
        }

        Ok(None)
    }

    /// Resolves a canonical actor ID from a client-supplied target string.
    ///
    /// # Supported address formats
    ///
    /// | Format | Example | Behavior |
    /// |--------|---------|----------|
    /// | `instance:type` | `vu0:gen_server` | O(1) registry lookup; if miss + type is virtual, prime on-demand |
    /// | bare `type` | `gen_server` | Pick a random live instance of that type (load-balancing) |
    /// | canonical `//` | `vu0//gen_server::ns@node` | Returned as-is; reactivates virtual if definition exists |
    ///
    /// Any other format (e.g. reversed `type:instance`) is rejected and returns `None`.
    ///
    /// # Why `instance:type` and not `type:instance`
    ///
    /// `build_canonical_actor_id(name, actor_type)` takes name first. The short form mirrors this
    /// order so the hot path (Step 1 below) is a single O(1) HashMap lookup with no ambiguity.
    pub async fn canonical_actor_id_from_client_target(
        &self,
        ctx: &RequestContext,
        requested_actor_type: &str,
    ) -> Option<String> {
        if requested_actor_type.contains("//") {
            // Canonical actor ID passed directly — prime instance from named definition
            // so reactivation after explicit stop re-derives init from declaration args.
            //
            // Decision: this method returns the id as given and does NOT authorize it (callers
            // do: `route_actor_request` and the HTTP stop route compare its namespace with the
            // request's), but priming is a side effect, so it only happens for a namespace the
            // caller's grant covers. A caller must keep its namespace check before or after this
            // call; the priming guard makes the order irrelevant for the side effect.
            if let Some(actor_id) = plexspaces_actor::ActorId::from_canonical(requested_actor_type)
                .ok()
                .filter(|id| ctx.authorize_namespace(id.namespace()).is_ok())
            {
                if let Some(manager) = self.service_locator.virtual_actor_manager().await {
                    let name = actor_id.name();
                    if let Some(def) = manager
                        .get_virtual_actor_definition(ctx, actor_id.namespace(), name)
                        .await
                    {
                        manager
                            .prime_instance_from_definition(ctx, &actor_id, &def)
                            .await;
                    }
                }
            }
            return Some(requested_actor_type.to_string());
        }

        if !requested_actor_type.contains(':') {
            // Bare type — delegate to resolve_actor_target for random-instance selection.
            return self
                .resolve_actor_target(ctx, requested_actor_type)
                .await
                .ok();
        }

        let (instance_name, actor_type) = requested_actor_type.split_once(':')?;
        if instance_name.is_empty() || actor_type.is_empty() {
            return None;
        }

        self.resolve_instance_type_target(ctx, instance_name, actor_type)
            .await
    }

    /// Resolves the `instance:type` short form (Steps 1-4 of
    /// [`Self::canonical_actor_id_from_client_target`]).
    async fn resolve_instance_type_target(
        &self,
        ctx: &RequestContext,
        instance_name: &str,
        actor_type: &str,
    ) -> Option<String> {
        let namespace = ctx.namespace().to_string();

        // Step 1: O(1) — direct registry lookup for live actors.
        if let Ok(candidate_id) =
            self.build_canonical_actor_id(instance_name, actor_type, &namespace, &self.local_node_id)
        {
            if let Some(registry) = self.service_locator.actor_registry().await {
                if registry.lookup_actor(ctx, &candidate_id).await.is_some() {
                    return Some(candidate_id.to_string());
                }
            }

            // Step 2: actor not live in actors map — check virtual manager and type registrations.
            if let Some(manager) = self.service_locator.virtual_actor_manager().await {
                if let Some(resolved) = self
                    .resolve_via_virtual_manager(
                        &manager,
                        ctx,
                        &candidate_id,
                        instance_name,
                        actor_type,
                    )
                    .await
                {
                    return Some(resolved);
                }
            }

            // Step 4: all dynamic lookups missed — caller supplied both instance name and actor
            // type explicitly (e.g. "weather:weather_actor_wasm"), so build the canonical ID
            // directly.  The actor may not be live yet; the caller is responsible for
            // activating it (e.g. via ActorRegistry::tell/ask).
            return Some(candidate_id.to_string());
        }

        None
    }

    /// Steps 2-3 of `instance:type` resolution: the instance index, registered virtual types and
    /// named virtual actor definitions. `None` when none of them knows the target.
    async fn resolve_via_virtual_manager(
        &self,
        manager: &plexspaces_actor::VirtualActorManager,
        ctx: &RequestContext,
        candidate_id: &ActorId,
        instance_name: &str,
        actor_type: &str,
    ) -> Option<String> {
        let namespace = ctx.namespace().to_string();

        // Step 2a: actor already registered in the instance-level index (e.g. lazy spawn via
        // node.spawn() with VirtualActorFacet). Not yet running but the spec is already stored
        // in the virtual_actors map — activation happens inside ActorRegistry::tell/ask.
        if manager.get_metadata(ctx, candidate_id).await.is_some() {
            return Some(candidate_id.to_string());
        }

        // Step 2b: registered virtual type — prime the instance spec on-demand so the factory
        // has a per-instance entry with refreshed init args before the first activation.
        if let Some(type_meta) = manager.get_virtual_actor_type(ctx, &namespace, actor_type).await {
            manager
                .prime_instance_from_definition(ctx, candidate_id, &type_meta)
                .await;
            return Some(candidate_id.to_string());
        }

        // Step 3a: look up actor_type as a named virtual actor definition slot.
        // Handles WASM apps where multiple named roles share one behavior class:
        // "alerts:channel" → instance_name="alerts", actor_type="channel"
        // "channel" is a named definition whose actor_type provides the real behavior.
        if let Some(def) = manager.get_virtual_actor_definition(ctx, &namespace, actor_type).await {
            let real_actor_type = def.spec.identity.as_ref().map(|id| id.actor_type.as_str()).unwrap_or(actor_type);
            if let Ok(real_id) = self.build_canonical_actor_id(instance_name, real_actor_type, &namespace, &self.local_node_id) {
                manager.prime_instance_from_definition(ctx, &real_id, &def).await;
                return Some(real_id.to_string());
            }
        }

        // Step 3b: look up instance_name as a named virtual actor definition slot.
        // Handles the "definition_name:instance_id" pattern where the left side is the
        // definition name (e.g. "weather") and the right side is the specific instance
        // (e.g. "session-1"): "weather:session-1" → "session-1//weather_actor_wasm::ns@node"
        if let Some(def) = manager.get_virtual_actor_definition(ctx, &namespace, instance_name).await {
            let real_actor_type = def.spec.identity.as_ref().map(|id| id.actor_type.as_str()).unwrap_or(instance_name);
            if let Ok(real_id) = self.build_canonical_actor_id(actor_type, real_actor_type, &namespace, &self.local_node_id) {
                manager.prime_instance_from_definition(ctx, &real_id, &def).await;
                return Some(real_id.to_string());
            }
        }

        None
    }

    pub(crate) async fn canonical_actor_id_for_runtime_target(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
    ) -> Result<String, String> {
        if actor_id.contains("//") {
            return Ok(actor_id.to_string());
        }

        self.canonical_actor_id_from_client_target(ctx, actor_id)
            .await
            .ok_or_else(|| {
                format!(
                    "Failed to resolve actor target '{}' in tenant '{}', namespace '{}'",
                    actor_id,
                    ctx.tenant_id(),
                    ctx.namespace()
                )
            })
    }

    pub(crate) async fn resolve_actor_target(
        &self,
        ctx: &RequestContext,
        requested_actor_type: &str,
    ) -> Result<String, Status> {
        let actor_registry = self.get_actor_registry().await;
        let discovered_actor_ids = actor_registry
            .discover_actors_by_type(ctx, requested_actor_type)
            .await;
        let mut active_actor_ids = Vec::with_capacity(discovered_actor_ids.len());
        for actor_id in &discovered_actor_ids {
            if actor_registry.lookup_actor(ctx, actor_id).await.is_some() {
                active_actor_ids.push(actor_id.clone());
            }
        }

        if !active_actor_ids.is_empty() {
            if active_actor_ids.len() == 1 {
                return Ok(active_actor_ids[0].to_string());
            }
            use rand::Rng;
            let mut rng = rand::thread_rng();
            let idx = rng.gen_range(0..active_actor_ids.len());
            return Ok(active_actor_ids[idx].to_string());
        }

        self.resolve_target_actor_id_for_type_lookup(
            ctx,
            requested_actor_type,
            &discovered_actor_ids,
        )
        .await
    }

    pub(crate) async fn route_actor_request(
        &self,
        ctx: RequestContext,
        requested_actor_type: &str,
        mut message: Message,
        wait_for_response: bool,
        timeout: Option<Duration>,
    ) -> Result<(String, String, Option<Message>), Status> {
        // If the target already looks like a canonical ID, skip resolution. The namespace the id
        // names is authorized like any other: the lookup is scoped by tenant only, so an id of
        // another namespace would otherwise be reached under this request's authorization.
        let requested_target = if requested_actor_type.contains("//") {
            let target = self.parse_canonical_actor_id(requested_actor_type)?;
            authorize(&ctx, target.namespace())?;
            requested_actor_type.to_string()
        } else {
            self.canonical_actor_id_from_client_target(&ctx, requested_actor_type)
                .await
                .ok_or_else(|| {
                    Status::not_found(format!(
                        "Actor '{}' not found in tenant '{}', namespace '{}'",
                        requested_actor_type,
                        ctx.tenant_id(),
                        ctx.namespace()
                    ))
                })?
        };
        Self::set_message_receiver_id(&mut message, &requested_target);

        self.route_message(
            ctx,
            &requested_target,
            message,
            wait_for_response,
            timeout,
        )
        .await
        .map(|(message_id, reply)| (requested_target, message_id, reply))
    }

    /// Send a message to an actor (local or remote).
    ///
    /// All messages — including ask() replies — route through `ActorRegistry::tell()`/`ask()`,
    /// which handles local delivery (virtual actor activation, temporary-sender reply routing
    /// via `PendingAsks` oneshot channels) and gRPC for remote delivery.
    ///
    /// ## Arguments
    /// * `actor_id` - Canonical actor ID in format `name//actor_type::namespace@node_id`
    /// * `message` - Message to send
    /// * `routing_ctx` - Tenant and namespace the message is sent under
    ///
    /// ## Returns
    /// Message ID if successful
    pub async fn send_message(
        &self,
        actor_id: &str,
        message: Message,
        routing_ctx: &RequestContext,
    ) -> Result<String, plexspaces_service_traits::ActorSendError> {
        use plexspaces_service_traits::ActorSendError;
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(
                "🟪 [ACTOR_SERVICE::send_message] START: message_id={}, actor_id={}, sender={:?}, receiver={}, message_type={}, correlation_id={:?}",
                message.id, actor_id, message.sender_id, message.receiver_id, message.message_type, message.correlation_id
            );
        }

        // Route all messages through the unified routing module.
        // `actor_id` MUST be a full canonical ID. gRPC handlers resolve type names to canonical
        // IDs at the transport boundary; WASM actors must supply canonical IDs from PGs or config.
        // The caller supplies the routing context (its tenant and namespace); a sender id names
        // no tenant, so one is never guessed from it.
        let ctx = routing_ctx.clone();

        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(
                "🟪 [ACTOR_SERVICE::send_message] NORMAL ROUTING: message_id={}, actor_id={}, calling route_message",
                message.id, actor_id
            );
        }
        let routed_actor_id = self
            .canonical_actor_id_for_runtime_target(&ctx, actor_id)
            .await
            .map_err(|e| ActorSendError::NotFound(format!("Failed to resolve actor target: {}", e)))?;
        let (msg_id, _) = self
            .route_message(ctx, &routed_actor_id, message, false, None)
            .await
            .map_err(|status| {
                // The status code carries the kind; only the text is rendered for the caller.
                let text = format!("Failed to send message: {}", status.message());
                // A failed remote hop is INTERNAL for public callers; the peer's own code, kept
                // as the status source, tells this in-process caller the kind.
                match peer_code(&status).unwrap_or_else(|| status.code()) {
                    tonic::Code::NotFound => ActorSendError::NotFound(text),
                    tonic::Code::Unavailable | tonic::Code::DeadlineExceeded => {
                        ActorSendError::Unavailable(text)
                    }
                    _ => ActorSendError::Failed(text),
                }
            })?;
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(
                "🟪 [ACTOR_SERVICE::send_message] COMPLETED: message_id={}, actor_id={}",
                msg_id,
                actor_id
            );
        }
        Ok(msg_id)
    }

    /// Send a message to a canonical actor ID and wait for the reply.
    ///
    /// `actor_id` **must** be a full canonical ID (`name//type::namespace@node`).
    /// gRPC API handlers (`ask_reply`, `send_message`) resolve type names to canonical IDs
    /// at the transport boundary via `route_actor_request`.  WASM actors must always supply
    /// canonical IDs obtained from Process Groups, TupleSpace, or explicit configuration.
    pub async fn send_message_and_wait(
        &self,
        actor_id: &str,
        message: Message,
        timeout: Option<std::time::Duration>,
        ctx: RequestContext,
    ) -> Result<Message, Box<dyn std::error::Error + Send + Sync>> {
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(
                "🟪 [ACTOR_SERVICE::send_message_and_wait] START: message_id={}, actor_id={}, sender={:?}, receiver={}, message_type={}, correlation_id={:?}, timeout={:?}",
                message.id, actor_id, message.sender_id, message.receiver_id, message.message_type, message.correlation_id, timeout
            );
        }

        let routed_actor_id = self
            .canonical_actor_id_for_runtime_target(&ctx, actor_id)
            .await
            .map_err(|e| format!("Failed to resolve actor target: {}", e))?;
        let target_actor_id = self
            .parse_canonical_actor_id(&routed_actor_id)
            .map_err(|e| e.to_string())?;
        let node_id = target_actor_id.node_id().to_string();

        if node_id == self.local_node_id {
            self.ask_local_actor(&ctx, &target_actor_id, message, timeout).await
        } else {
            // REMOTE: Use route_message (which handles remote routing via gRPC)
            if tracing::enabled!(tracing::Level::TRACE) {
                tracing::trace!(
                    "🟪 [ACTOR_SERVICE::send_message_and_wait] REMOTE: message_id={}, actor_id={}, calling route_message",
                    message.id, routed_actor_id
                );
            }
            let (_, response) = self
                .route_message(ctx, &routed_actor_id, message, true, timeout)
                .await
                .map_err(|e| format!("Failed to send message and wait: {}", e))?;

            if tracing::enabled!(tracing::Level::TRACE) {
                tracing::trace!(
                    "🟪 [ACTOR_SERVICE::send_message_and_wait] REMOTE COMPLETED: actor_id={}, has_response={}",
                    actor_id, response.is_some()
                );
            }
            response.ok_or_else(|| "No response received".into())
        }
    }

    /// LOCAL: use ActorRegistry ask() so virtual activation stays inside the registry.
    async fn ask_local_actor(
        &self,
        ctx: &RequestContext,
        target_actor_id: &ActorId,
        message: Message,
        timeout: Option<std::time::Duration>,
    ) -> Result<Message, Box<dyn std::error::Error + Send + Sync>> {
        let registry = self.get_actor_registry().await;
        let timeout_duration = timeout.unwrap_or(std::time::Duration::from_secs(5));
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(
                "🟪 [ACTOR_SERVICE::send_message_and_wait] LOCAL: message_id={}, actor_id={}, calling ActorRegistry::ask()",
                message.id, target_actor_id
            );
        }
        let result = registry
            .ask(ctx, target_actor_id, message, timeout_duration)
            .await
            // A `Status`, so the caller can tell a denial from a failure.
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(Status::from(e)) });
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(
                "🟪 [ACTOR_SERVICE::send_message_and_wait] LOCAL COMPLETED: actor_id={}, result={:?}",
                target_actor_id, result.is_ok()
            );
        }
        result
    }

    /// Helper function to create ActorRef for local actor
    /// Tries to get mailbox from actor instance and create local ActorRef, falls back to remote if unavailable
    pub(crate) async fn create_actor_ref_for_local_actor(
        ctx: &RequestContext,
        registry: &Arc<ActorRegistry>,
        actor_id: &ActorId,
        local_node_id: &str,
    ) -> plexspaces_actor::ActorRef {
        plexspaces_actor::ActorRef::remote(
            actor_id.clone(),
            ctx.tenant_id().to_string(),
            ctx.namespace().to_string(),
            local_node_id.to_string(),
            Arc::clone(registry),
            plexspaces_proto::actor::v1::ActorVisibility::ActorVisibilityPublic,
        )
    }

    /// Route message to local or remote actor.
    ///
    /// # Arguments
    /// * `ctx` - RequestContext with tenant_id and namespace (required for proper isolation) - FIRST PARAMETER
    /// * `actor_id` - Target canonical actor ID
    /// * `message` - Message to send
    /// * `wait_for_response` - Whether to wait for reply
    /// * `timeout` - Optional timeout for request-reply
    ///
    /// # Returns
    /// * `Ok(message_id, response)` - Message delivered successfully
    /// * `Err(Status)` - Delivery failed
    ///
    /// ## Note
    /// Made public for use by ActorService trait implementation.
    /// Delegates to unified routing module.
    pub async fn route_message(
        &self,
        ctx: RequestContext,
        actor_id: &str,
        message: Message,
        wait_for_response: bool,
        timeout: Option<std::time::Duration>,
    ) -> Result<(String, Option<Message>), Status> {
        let target_id = plexspaces_actor::ActorId::from_canonical(actor_id).map_err(|e| {
            Status::invalid_argument(format!("Invalid actor ID '{}': {}", actor_id, e))
        })?;

        // Local actors: use ActorRegistry (handles virtual activation, temp senders, etc.)
        // Remote actors: use direct gRPC to avoid registry → ActorService → registry recursion.
        let is_remote = target_id.node_id() != self.local_node_id;

        if is_remote {
            self.route_remote(&ctx, &target_id, message, wait_for_response, timeout)
                .await
        } else {
            self.route_local(&ctx, &target_id, message, wait_for_response, timeout)
                .await
        }
    }

    /// Delivers to an actor on another node over the transport client.
    async fn route_remote(
        &self,
        ctx: &RequestContext,
        target_id: &ActorId,
        message: Message,
        wait_for_response: bool,
        timeout: Option<std::time::Duration>,
    ) -> Result<(String, Option<Message>), Status> {
        let message_id = message.id.clone();
        let node_id = target_id.node_id().to_string();
        let transport = match self.service_locator.get_clients_manager().await {
            Some(clients) => clients.actor_transport_client().await,
            None => None,
        }
        .ok_or_else(|| Status::internal("ActorTransportClient not available"))?;

        let target = RemoteTarget {
            ctx,
            node_id: &node_id,
            target_id,
        };
        if wait_for_response {
            let reply = remote_ask(transport.as_ref(), &target, message, timeout).await?;
            Ok((message_id, Some(reply)))
        } else {
            remote_send(transport.as_ref(), &target, message).await?;
            Ok((message_id, None))
        }
    }

    /// Delivers to an actor on this node through the registry (virtual activation, temp senders).
    async fn route_local(
        &self,
        ctx: &RequestContext,
        target_id: &ActorId,
        message: Message,
        wait_for_response: bool,
        timeout: Option<std::time::Duration>,
    ) -> Result<(String, Option<Message>), Status> {
        let message_id = message.id.clone();
        let registry = self
            .service_locator
            .actor_registry()
            .await
            .ok_or_else(|| Status::internal("ActorRegistry unavailable"))?;

        if wait_for_response {
            let timeout = timeout.unwrap_or(std::time::Duration::from_secs(30));
            registry
                .ask(ctx, target_id, message, timeout)
                .await
                .map(|reply| (message_id, Some(reply)))
                .map_err(Status::from)
        } else {
            // Control messages are refused: cross-node EXIT/DOWN arrive through NotifyActorDown.
            registry
                .tell(ctx, target_id, message)
                .await
                .map(|()| (message_id, None))
                .map_err(Status::from)
        }
    }

    /// Send message to actor with location transparency
    ///
    /// ## Purpose
    /// Public API for sending messages to local or remote actors.
    /// Automatically routes to the correct node based on the canonical actor ID.
    ///
    /// ## Arguments
    /// * `actor_id` - Target canonical actor ID
    /// * `message` - Message to send
    /// * `wait_for_response` - Whether to wait for reply (ask pattern)
    /// * `timeout` - Optional timeout for request-reply
    ///
    /// ## Returns
    /// * `Ok((message_id, Some(reply)))` - For ask pattern with reply
    /// * `Ok((message_id, None))` - For tell pattern (fire-and-forget)
    /// * `Err(...)` - Delivery failed
    ///
    /// ## Example
    /// ```rust,ignore
    /// // Fire-and-forget (tell)
    /// let (msg_id, _) = actor_service.send(
    ///     "payment//payment::default@node1",
    ///     message,
    ///     false,
    ///     None
    /// ).await?;
    ///
    /// // Request-reply (ask)
    /// let (msg_id, Some(reply)) = actor_service.send(
    ///     "inventory//inventory::default@node2",
    ///     message,
    ///     true,
    ///     Some(Duration::from_secs(5))
    /// ).await?;
    /// ```
    pub async fn send(
        &self,
        ctx: RequestContext,
        actor_id: &str,
        message: Message,
        wait_for_response: bool,
        timeout: Option<std::time::Duration>,
    ) -> Result<(String, Option<Message>), String> {
        self.route_message(ctx, actor_id, message, wait_for_response, timeout)
            .await
            .map_err(|e| e.to_string())
    }
}
