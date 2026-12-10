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

//! [`ActorServiceImpl`]: the type, its constructor and the request helpers shared by the
//! handler modules (caller context, canonical ids, message construction).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tonic::Status;

use super::partition;
use crate::ServiceLocatorImpl;
use plexspaces_actor::grpc_request_context::{authorize_embedded, authorized_request_context};
use plexspaces_actor::ServiceLocator as _;
use plexspaces_actor::{ActorId, ActorRegistry, RequestContext, RequestContextExt};
use plexspaces_proto::actor::v1::ShardGroup;

/// Credentials a caller presents to authenticate a request. They must never reach actor code,
/// which can log, store or echo what it receives.
pub(super) const CREDENTIAL_HEADERS: [&str; 4] = ["authorization", "proxy-authorization", "cookie", "set-cookie"];

/// True for a request header an actor message must not carry: a credential, an identity header
/// the gateway stamps from verified claims, or the node-call-kind marker.
pub(super) fn is_withheld_from_actors(name: &str) -> bool {
    let matches = |withheld: &&str| name.eq_ignore_ascii_case(withheld);
    CREDENTIAL_HEADERS.iter().any(matches)
        || plexspaces_grpc_middleware::jwt::IDENTITY_HEADERS.iter().any(matches)
        || name.eq_ignore_ascii_case(plexspaces_actor::NODE_CALL_KIND_HEADER)
}

/// ActorService implementation - gRPC gateway for actor messaging
///
/// ## Responsibilities
/// - Route messages to local or remote actors based on canonical actor IDs
/// - Lookup actors/nodes in ObjectRegistry
/// - Deliver messages to local actors via ActorRef
/// - Forward messages to remote nodes via gRPC
/// - Emit metrics for all operations
pub struct ActorServiceImpl {
    /// ServiceLocator for service access and gRPC client caching
    /// Stored as ServiceLocatorImpl (concrete type) to access ActorFactory inherent methods
    /// ServiceLocatorImpl is the only production implementation, so this is safe and production-grade
    pub(super) service_locator: Arc<ServiceLocatorImpl>,

    /// Local node ID (for routing decisions)
    pub(super) local_node_id: String,

    /// ShardGroups registry keyed by (tenant, namespace, group_id): a caller can only reach
    /// groups created in its own scope, so equal group ids in different scopes never collide.
    pub(super) shard_groups:
        Arc<tokio::sync::RwLock<std::collections::HashMap<partition::ShardGroupKey, ShardGroup>>>,

    /// Group keys whose shards are being spawned: a concurrent create of the same key is refused
    /// before it spawns anything (see `partition::create`).
    pub(super) groups_being_created:
        Arc<std::sync::Mutex<std::collections::HashSet<partition::ShardGroupKey>>>,

    /// The local shard stops still running, one per actor (see `partition::create::LocalStops`).
    pub(super) local_stops: partition::create::LocalStops,
}

impl ActorServiceImpl {
    /// Create new ActorService
    ///
    /// # Arguments
    /// * `service_locator` - ServiceLocatorImpl for service access and gRPC client caching
    /// * `local_node_id` - ID of this node
    ///
    /// # Note
    /// Services (ActorRegistry with PendingAsks) should already be registered in ServiceLocator
    /// before creating ActorServiceImpl. They will be retrieved synchronously if runtime is available,
    /// otherwise on first async access.
    ///
    /// # Design
    /// Uses `ServiceLocatorImpl` directly (not trait) to access ActorFactory inherent methods.
    /// This is production-grade because ServiceLocatorImpl is the only production implementation.
    pub fn new(service_locator: Arc<ServiceLocatorImpl>, local_node_id: String) -> Self {
        // Services will be retrieved from ServiceLocator on first use
        // This avoids "Cannot start a runtime from within a runtime" errors
        ActorServiceImpl {
            service_locator,
            local_node_id,
            shard_groups: Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
            groups_being_created: Default::default(),
            local_stops: Default::default(),
        }
    }

    /// Returns the service locator for this actor service
    pub fn service_locator(&self) -> Arc<ServiceLocatorImpl> {
        self.service_locator.clone()
    }

    /// The verified context of a gRPC request (`labels` take part in deriving it), or
    /// `INVALID_ARGUMENT`; `PERMISSION_DENIED` when the caller's grant does not cover the
    /// context's own namespace.
    ///
    /// Decision: the final namespace is authorized here, at the one place every handler builds
    /// its caller context. The context layer leaves an EMPTY namespace to the services (many
    /// methods name none), so this is where a restricted token without `x-namespace` is
    /// refused; a held `*`, an admin and a delegated node call (which carries `*`) pass.
    /// Rejected alternative: authorizing in each handler (a missed handler stays open).
    pub(super) async fn caller_context(
        &self,
        metadata: &tonic::metadata::MetadataMap,
        extensions: &tonic::codegen::http::Extensions,
        labels: &HashMap<String, String>,
    ) -> Result<RequestContext, Status> {
        let service_locator_trait: Arc<dyn plexspaces_actor::ServiceLocator> =
            self.service_locator.clone();
        authorized_request_context(
            metadata,
            extensions,
            labels,
            &service_locator_trait,
            plexspaces_actor::FallbackStatus::InvalidArgument,
            "Invalid request context: ",
        )
        .await
    }

    /// The gRPC status of a refused or failed request context.
    fn context_status(error: &plexspaces_actor::RequestContextError) -> Status {
        plexspaces_actor::request_context_status(
            error,
            plexspaces_actor::FallbackStatus::InvalidArgument,
            "Invalid request context: ",
        )
    }

    /// The caller's tenant in `namespace`, defaulting to the caller's own namespace.
    ///
    /// Authorizes the namespace against the caller's grant and keeps the grant on the routing
    /// context (`derive_in_namespace`), so routing work stays restricted; `PermissionDenied`
    /// when the caller may not reach it.
    pub(super) fn routing_context(
        ctx: &RequestContext,
        namespace: &str,
    ) -> Result<RequestContext, Status> {
        let namespace = if namespace.is_empty() {
            ctx.namespace()
        } else {
            namespace
        };
        ctx.derive_in_namespace(namespace)
            .map_err(|e| Self::context_status(&e))
    }

    /// The context a spawn runs in: the caller's tenant in the spec's namespace (the caller's
    /// own when the spec names none), once the caller's grant covers that namespace and the
    /// namespace of a canonical actor id in `identity.name`.
    ///
    /// Decision: the derived context keeps the grant (`derive_in_namespace`) instead of being
    /// rebuilt unrestricted, and every spawn path calls this before it has a side effect.
    pub(super) fn spawn_context(
        ctx: &RequestContext,
        namespace: &str,
        identity_name: &str,
    ) -> Result<RequestContext, Status> {
        let spawn_ctx = Self::routing_context(ctx, namespace)?;
        authorize_embedded(&spawn_ctx, identity_name)?;
        Ok(spawn_ctx)
    }

    /// Authorizes the namespaces of the `sender_id` and `reply_to` a caller puts on a message.
    ///
    /// Decision: both are authorized BEFORE the message is routed. Attack: a restricted caller
    /// sends to a replying actor of its own namespace with `sender_id` set to an actor of another
    /// namespace and a correlation id; the actor's reply (or error reply) is sent to that
    /// sender with an unrestricted context and lands in the other namespace. Rejected
    /// alternatives: overwriting the sender with a temporary one (breaks the remote actor-to-actor
    /// tells that carry the real sender) and clearing it (loses the reply route).
    pub(super) fn authorize_reply_addresses(
        ctx: &RequestContext,
        sender_id: &str,
        reply_to: &str,
    ) -> Result<(), Status> {
        authorize_embedded(ctx, sender_id)?;
        authorize_embedded(ctx, reply_to)
    }

    /// [`Self::authorize_reply_addresses`] for every message a shard-group request carries.
    pub(super) fn authorize_messages<'a>(
        ctx: &RequestContext,
        messages: impl IntoIterator<Item = &'a plexspaces_proto::common::v1::Message>,
    ) -> Result<(), Status> {
        messages
            .into_iter()
            .try_for_each(|m| Self::authorize_reply_addresses(ctx, &m.sender_id, &m.reply_to))
    }

    pub(super) fn build_canonical_actor_id(
        &self,
        name: &str,
        actor_type: &str,
        namespace: &str,
        node_id: &str,
    ) -> Result<ActorId, Status> {
        ActorId::new(name, actor_type, namespace, node_id).map_err(|e| {
            Status::invalid_argument(format!(
                "Invalid actor identity name='{}' actor_type='{}' namespace='{}' node_id='{}': {}",
                name, actor_type, namespace, node_id, e
            ))
        })
    }

    pub(super) fn parse_canonical_actor_id(&self, actor_id: &str) -> Result<ActorId, Status> {
        ActorId::from_canonical(actor_id).map_err(|e| {
            Status::invalid_argument(format!("Invalid canonical actor id '{}': {}", actor_id, e))
        })
    }

    /// Get ActorRegistry from ServiceLocator (lazy initialization)
    pub(super) async fn get_actor_registry(&self) -> Arc<ActorRegistry> {
        self.service_locator
            .actor_registry()
            .await
            .expect("ActorRegistry must be registered in ServiceLocator")
    }

    /// The longest ask timeout a caller may request; a longer one is clamped, so a request
    /// cannot pin a reply-tracker entry and a task for good.
    pub(super) const MAX_ASK_TIMEOUT: Duration = Duration::from_secs(3600);

    /// A request duration; absent, negative or malformed is `None` (the caller's default).
    pub(super) fn duration_from_proto(duration: Option<prost_types::Duration>) -> Option<Duration> {
        let d = duration?;
        let seconds = u64::try_from(d.seconds).ok()?;
        let nanos = u32::try_from(d.nanos).ok().filter(|n| *n < 1_000_000_000)?;
        Some(Duration::new(seconds, nanos).min(Self::MAX_ASK_TIMEOUT))
    }

    /// The name of an actor spawned without one: a ULID, unique even when two spawns share a
    /// clock tick.
    pub(super) fn anonymous_actor_name() -> String {
        format!("actor-{}", ulid::Ulid::new())
    }

    /// The metadata of an actor message built from a request: the request headers without
    /// credentials or identity, plus the HTTP path and subpath.
    ///
    /// Design decision: the credentials ([`CREDENTIAL_HEADERS`]), the identity headers the
    /// gateway stamps from verified claims (`IDENTITY_HEADERS`) and the node-call-kind marker
    /// are dropped (names compared case-insensitively); everything else is forwarded. This is
    /// the one place every caller (the HTTP bridge and direct gRPC `AskReply`/`SendMessage`)
    /// passes through, so a caller cannot make an actor see a forged `x-admin` or a bearer
    /// token. An actor learns its tenant from the request context, never by re-reading a token
    /// or a header, so stripping loses nothing it may rely on. Rejected alternatives: an
    /// allow-list of forwarded headers (would silently break actors that read application
    /// headers such as `content-type` or `x-request-id`), and stripping only in the HTTP
    /// gateway (leaves the gRPC path forwarding forged identity).
    pub(super) fn build_message_metadata(
        headers: &HashMap<String, String>,
        path: &str,
        subpath: &str,
    ) -> HashMap<String, String> {
        let mut metadata: HashMap<String, String> = headers
            .iter()
            .filter(|(name, _)| !is_withheld_from_actors(name))
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        if !path.is_empty() {
            metadata.insert("http_path".to_string(), path.to_string());
        }
        if !subpath.is_empty() {
            metadata.insert("http_subpath".to_string(), subpath.to_string());
        }
        metadata
    }

    pub(super) fn build_request_payload(
        payload: &[u8],
        query_params: &HashMap<String, String>,
        http_method: &str,
    ) -> Result<Vec<u8>, Status> {
        if http_method.eq_ignore_ascii_case("GET") {
            serde_json::to_vec(query_params)
                .map_err(|e| Status::internal(format!("Failed to serialize query params: {}", e)))
        } else {
            Ok(payload.to_vec())
        }
    }

    /// Check if service should accept requests (not shutting down)
    ///
    /// ## Purpose
    /// Verifies that the node is not shutting down before processing requests.
    /// This ensures graceful shutdown: stop accepting new requests but complete in-progress ones.
    ///
    /// ## Returns
    /// `Ok(())` if service is accepting requests, `Err(Status::unavailable)` if shutting down
    pub(super) async fn check_accepting_requests(&self) -> Result<(), Status> {
        if self.service_locator.is_shutdown_requested() {
            return Err(Status::unavailable(
                "Service is shutting down and not accepting new requests",
            ));
        }
        Ok(())
    }
}

/// Implement Service trait for ActorServiceImpl (for ServiceLocator registration)
impl plexspaces_actor::Service for ActorServiceImpl {
    fn service_name(&self) -> String {
        "ActorServiceImpl".to_string()
    }
}

#[cfg(test)]
mod request_value_tests {
    use super::*;

    fn secs(seconds: i64, nanos: i32) -> Option<prost_types::Duration> {
        Some(prost_types::Duration { seconds, nanos })
    }

    #[test]
    fn a_request_duration_that_is_negative_or_malformed_falls_back_and_a_long_one_is_clamped() {
        let parse = ActorServiceImpl::duration_from_proto;
        assert_eq!(parse(None), None);
        assert_eq!(parse(secs(2, 500_000_000)), Some(Duration::new(2, 500_000_000)));
        // `-1 s + 1e9 ns` used to wrap to `u64::MAX` seconds and panic on the addition.
        assert_eq!(parse(secs(-1, 1_000_000_000)), None);
        assert_eq!(parse(secs(-1, 0)), None);
        assert_eq!(parse(secs(1, -1)), None);
        assert_eq!(parse(secs(1, 1_000_000_000)), None);
        assert_eq!(parse(secs(i64::MAX, 0)), Some(ActorServiceImpl::MAX_ASK_TIMEOUT));
    }

    #[test]
    fn anonymous_actor_names_are_unique_ulids() {
        let (a, b) = (ActorServiceImpl::anonymous_actor_name(), ActorServiceImpl::anonymous_actor_name());
        assert_ne!(a, b);
        let ulid = a.strip_prefix("actor-").expect("prefix");
        assert!(ulid.parse::<ulid::Ulid>().is_ok(), "{a}");
    }
}
