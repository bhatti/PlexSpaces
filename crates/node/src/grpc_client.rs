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

//! gRPC client for remote actor communication
//!
//! Provides low-level client for sending messages to actors on remote nodes.
//! This is the foundation for the future high-level SDK.

use plexspaces_actor::{apply_request_context_to_grpc_metadata, RequestContext};
use plexspaces_proto::{
    actor::v1::{ActorSpawnSpec, ActorVisibility},
    common::v1::{ActorIdentity, Message as ProtoMessage},
    v1::actor::{
        DemonitorActorRequest, LinkActorRequest, MonitorActorRequest, SendMessageRequest,
        SpawnActorRequest, SpawnActorResponse, UnlinkActorRequest,
    },
    ActorServiceClient,
};
use tonic::Request;

/// Why a [`RemoteActorClient`] call failed.
///
/// The gRPC code is kept so callers and tests can tell an unreachable node (`Unavailable`)
/// from a refused request (`InvalidArgument`, `PermissionDenied`, ...) without parsing text.
#[derive(Debug, thiserror::Error)]
pub enum RemoteClientError {
    /// The node address could not be turned into a channel.
    #[error("Invalid endpoint: {0}")]
    InvalidEndpoint(String),
    /// The node could not be reached or answered with an error status.
    #[error("{operation} failed: {message}")]
    Rpc {
        /// The client method that failed.
        operation: &'static str,
        /// The gRPC status code of the failure.
        code: tonic::Code,
        /// The status message.
        message: String,
    },
    /// The node returned an actor reference that does not parse.
    #[error("Failed to create SpawnedActorRef: {0}")]
    InvalidActorRef(String),
}

impl RemoteClientError {
    /// The gRPC status code, when the failure came from a call.
    pub fn code(&self) -> Option<tonic::Code> {
        match self {
            Self::Rpc { code, .. } => Some(*code),
            Self::InvalidEndpoint(_) | Self::InvalidActorRef(_) => None,
        }
    }

    fn rpc(operation: &'static str) -> impl FnOnce(tonic::Status) -> Self {
        move |status| Self::Rpc {
            operation,
            code: status.code(),
            message: status.message().to_string(),
        }
    }
}

/// Client for communicating with remote actor nodes via gRPC
///
/// ## Purpose
/// Low-level wrapper over gRPC ActorServiceClient for remote actor communication.
/// Future high-level SDK will build on top of this.
///
/// ## Examples
/// ```no_run
/// # use plexspaces_node::grpc_client::RemoteActorClient;
/// # use plexspaces_proto::common::v1::Message as ProtoMessage;
/// # async fn example() -> Result<(), plexspaces_node::grpc_client::RemoteClientError> {
/// let mut client = RemoteActorClient::connect("http://localhost:8000").await?;
///
/// let message = ProtoMessage {
///     id: "msg-1".to_string(),
///     receiver_id: "gen_server".to_string(),
///     message_type: "call".to_string(),
///     payload: vec![1, 2, 3],
///     ..Default::default()
/// };
///
/// client.send_message(message).await?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone)] // Safe because tonic clients are Arc-based internally
pub struct RemoteActorClient {
    /// Node address
    node_address: String,
    /// gRPC client
    client: ActorServiceClient<plexspaces_actor::NodeChannel>,
    /// User token presented to a node that has authentication enabled.
    bearer_token: Option<String>,
}

impl RemoteActorClient {
    /// Construct from an already-established pooled channel.
    ///
    /// Prefer this over [`Self::connect`] when a
    /// [`plexspaces_actor::GrpcConnectionManager`] is available so that TCP
    /// connections are reused across calls.
    pub fn from_channel(
        node_address: impl Into<String>,
        channel: plexspaces_actor::NodeChannel,
    ) -> Self {
        RemoteActorClient {
            node_address: node_address.into(),
            client: plexspaces_actor::grpc_client!(ActorServiceClient, channel),
            bearer_token: None,
        }
    }

    /// Presents `token` (an API token or session JWT) as `authorization: Bearer ...` on every
    /// call. A node with authentication enabled refuses calls without one (`UNAUTHENTICATED`).
    pub fn with_bearer_token(mut self, token: impl Into<String>) -> Self {
        self.bearer_token = Some(token.into());
        self
    }

    fn authorize<T>(&self, mut request: Request<T>) -> Request<T> {
        if let Some(token) = &self.bearer_token {
            if let Ok(value) = format!("Bearer {token}").parse() {
                request.metadata_mut().insert("authorization", value);
            }
        }
        request
    }

    /// Connect to a remote node through a dedicated connection manager.
    ///
    /// Channels are lazy: an unreachable address surfaces on the first RPC, within
    /// [`plexspaces_actor::GRPC_CONNECT_TIMEOUT`]. This client presents no node token; it is for
    /// callers outside the cluster (add a user token with [`Self::with_bearer_token`]; nodes use
    /// the manager they already have via [`Self::from_channel`]).
    ///
    /// ## Arguments
    /// * `node_address` - Address of the remote node (e.g., "http://localhost:8000")
    ///
    /// ## Errors
    /// - Invalid address format
    pub async fn connect(node_address: &str) -> Result<Self, RemoteClientError> {
        let endpoint = if node_address.starts_with("http://") || node_address.starts_with("https://")
        {
            node_address.to_string()
        } else {
            format!("http://{}", node_address)
        };
        let connections = plexspaces_actor::GrpcConnectionManager::new(Some(1));
        let channel = connections
            .get_actor_service_connection(&endpoint, &endpoint)
            .await
            .map_err(|e| RemoteClientError::InvalidEndpoint(e.to_string()))?;
        Ok(Self::from_channel(endpoint, channel))
    }

    /// Send a message to a remote actor
    ///
    /// ## Arguments
    /// * `message` - Proto message to send
    ///
    /// ## Returns
    /// Message ID on success or error message
    ///
    /// ## Errors
    /// - Actor not found
    /// - Invalid message
    /// - Network errors
    pub async fn send_message(
        &mut self,
        message: ProtoMessage,
    ) -> Result<String, RemoteClientError> {
        let request = tonic::Request::new(SendMessageRequest {
            request_id: ulid::Ulid::new().to_string(),
            namespace: String::new(),
            actor_type: message.receiver_id.clone(),
            actor_name: String::new(),
            http_method: "POST".to_string(),
            payload: message.payload,
            headers: message.headers,
            query_params: Default::default(),
            path: String::new(),
            subpath: String::new(),
            sender_id: message.sender_id,
            message_type: if message.message_type.is_empty() {
                "cast".to_string()
            } else {
                message.message_type
            },
            correlation_id: message.correlation_id,
            reply_to: message.reply_to,
            message_id: message.id,
        });

        let response = self
            .client
            .send_message(self.authorize(request))
            .await
            .map_err(RemoteClientError::rpc("send_message"))?;

        let resp = response.into_inner();
        Ok(resp.message_id)
    }

    /// Get the node address this client is connected to
    pub fn node_address(&self) -> &str {
        &self.node_address
    }

    /// Spawn an actor on the remote node
    ///
    /// ## Purpose
    /// Creates a new actor on the remote node and returns an SpawnedActorRef for location-transparent messaging.
    ///
    /// ## Arguments
    /// * `target_node_id` - ID of the target node (where actor will be created)
    /// * `actor_type` - Type/name of the actor to spawn
    /// * `init_args` - String key/value arguments for [`ActorSpawnSpec::args`] (structured init; no JSON bytes)
    /// * `config` - Optional actor configuration
    /// * `labels` - Optional labels for the actor
    ///
    /// ## Note
    /// This helper leaves [`ActorSpawnSpec::role`] empty. For virtual definitions or dispatch
    /// roles, call `ActorServiceClient::spawn_actor` with a fully built `SpawnActorRequest`.
    ///
    /// ## Returns
    /// SpawnedActorRef for the newly created remote actor
    ///
    /// ## Errors
    /// - Connection failures
    /// - Invalid request
    /// - Actor creation failures
    ///
    /// ## Example
    /// ```no_run
    /// # use plexspaces_node::grpc_client::RemoteActorClient;
    /// # use plexspaces_proto::v1::actor::ActorConfig;
    /// # async fn example() -> Result<(), plexspaces_node::grpc_client::RemoteClientError> {
    /// let mut client = RemoteActorClient::connect("http://localhost:8000").await?;
    ///
    /// let actor_ref = client
    ///     .spawn_actor(
    ///         "node2",
    ///         "my-actor",
    ///         std::collections::HashMap::new(),
    ///         Some(ActorConfig::default()),
    ///         std::collections::HashMap::new(),
    ///     )
    ///     .await?;
    ///
    /// // Use actor_ref for location-transparent messaging
    /// # Ok(())
    /// # }
    /// ```
    pub async fn spawn_actor(
        &mut self,
        _target_node_id: &str,
        actor_type: &str,
        init_args: std::collections::HashMap<String, String>,
        config: Option<plexspaces_proto::v1::actor::ActorConfig>,
        labels: std::collections::HashMap<String, String>,
    ) -> Result<plexspaces_service_traits::SpawnedActorRef, RemoteClientError> {
        let spec = ActorSpawnSpec {
            identity: Some(ActorIdentity {
                name: String::new(),
                actor_type: actor_type.to_string(),
            }),
            role: String::new(),
            namespace: String::new(),
            tenant_id: String::new(),
            visibility: ActorVisibility::ActorVisibilityPublic as i32,
            behavior_kind: String::new(),
            args: init_args,
            facets: vec![],
            config,
            labels,
            ..Default::default()
        };
        let request = Request::new(SpawnActorRequest {
            request_id: ulid::Ulid::new().to_string(),
            spec: Some(spec),
            namespace: String::new(),
            instances_count: 1,
        });

        let response = self
            .client
            .spawn_actor(self.authorize(request))
            .await
            .map_err(RemoteClientError::rpc("spawn_actor"))?;

        let resp: SpawnActorResponse = response.into_inner();
        let actor_ref = plexspaces_service_traits::SpawnedActorRef::new(resp.actor_ref.into())
            .map_err(|e| RemoteClientError::InvalidActorRef(e.to_string()))?;

        Ok(actor_ref)
    }

    /// Register a one-way monitor: `supervisor_id` receives `__DOWN__` when `actor_id` terminates.
    ///
    /// Returns the `monitor_ref` ULID that can be passed to `demonitor`.
    pub async fn monitor_actor(
        &mut self,
        ctx: &RequestContext,
        actor_id: &str,
        supervisor_id: &str,
        supervisor_callback: &str,
    ) -> Result<String, RemoteClientError> {
        let mut req = Request::new(MonitorActorRequest {
            request_id: ulid::Ulid::new().to_string(),
            actor_id: actor_id.to_string(),
            supervisor_id: supervisor_id.to_string(),
            supervisor_callback: supervisor_callback.to_string(),
        });
        apply_request_context_to_grpc_metadata(ctx, req.metadata_mut());
        let resp = self
            .client
            .monitor_actor(self.authorize(req))
            .await
            .map_err(RemoteClientError::rpc("monitor_actor"))?;

        Ok(resp.into_inner().monitor_ref)
    }

    /// Cancel a monitor on the remote node that hosts `actor_id`.
    pub async fn demonitor_actor(
        &mut self,
        ctx: &RequestContext,
        actor_id: &str,
        supervisor_id: &str,
        monitor_ref: &str,
    ) -> Result<(), RemoteClientError> {
        let mut req = Request::new(DemonitorActorRequest {
            request_id: ulid::Ulid::new().to_string(),
            actor_id: actor_id.to_string(),
            supervisor_id: supervisor_id.to_string(),
            monitor_ref: monitor_ref.to_string(),
        });
        apply_request_context_to_grpc_metadata(ctx, req.metadata_mut());
        self.client
            .demonitor_actor(self.authorize(req))
            .await
            .map_err(RemoteClientError::rpc("demonitor_actor"))?;
        Ok(())
    }

    /// Create a bidirectional link between two actors on the remote node.
    pub async fn link_actor(
        &mut self,
        ctx: &RequestContext,
        actor_id: &str,
        linked_actor_id: &str,
    ) -> Result<(), RemoteClientError> {
        let mut req = Request::new(LinkActorRequest {
            request_id: ulid::Ulid::new().to_string(),
            actor_id: actor_id.to_string(),
            linked_actor_id: linked_actor_id.to_string(),
        });
        apply_request_context_to_grpc_metadata(ctx, req.metadata_mut());
        self.client
            .link_actor(self.authorize(req))
            .await
            .map_err(RemoteClientError::rpc("link_actor"))?;

        Ok(())
    }

    /// Remove a bidirectional link between two actors on the remote node.
    pub async fn unlink_actor(
        &mut self,
        ctx: &RequestContext,
        actor_id: &str,
        linked_actor_id: &str,
    ) -> Result<(), RemoteClientError> {
        let mut req = Request::new(UnlinkActorRequest {
            request_id: ulid::Ulid::new().to_string(),
            actor_id: actor_id.to_string(),
            linked_actor_id: linked_actor_id.to_string(),
        });
        apply_request_context_to_grpc_metadata(ctx, req.metadata_mut());
        self.client
            .unlink_actor(self.authorize(req))
            .await
            .map_err(RemoteClientError::rpc("unlink_actor"))?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_endpoint_formatting() {
        // Without scheme
        let addr = "localhost:8000";
        assert!(format!("http://{}", addr).starts_with("http://"));

        // With http scheme
        let addr = "http://localhost:8000";
        assert!(addr.starts_with("http://"));

        // With https scheme
        let addr = "https://localhost:8000";
        assert!(addr.starts_with("https://"));
    }

    use super::*;

    #[tokio::test]
    async fn an_unreachable_node_is_reported_as_unavailable() {
        // Channels connect lazily, so the first call reports the failure.
        let mut client = RemoteActorClient::connect("http://127.0.0.1:1").await.unwrap();
        let message = ProtoMessage { receiver_id: "nobody".into(), ..Default::default() };

        let error = client.send_message(message).await.unwrap_err();

        assert_eq!(error.code(), Some(tonic::Code::Unavailable), "{error}");
    }

    #[tokio::test]
    async fn a_configured_user_token_is_sent_as_a_bearer_authorization() {
        let client = RemoteActorClient::connect("http://127.0.0.1:1").await.unwrap();
        let plain = client.authorize(Request::new(()));
        assert!(plain.metadata().get("authorization").is_none());

        let authorized = client.with_bearer_token("abc");
        let request = authorized.authorize(Request::new(()));
        assert_eq!(request.metadata().get("authorization").unwrap(), "Bearer abc");
    }
}
