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

//! `ActorService` and `ActorFactory` traits.
//!
//! # Purpose
//! The narrow actor-operation interfaces that leaf crates (journaling facets, channels)
//! take through their constructors. They live in `plexspaces-service-traits` so those
//! crates do not depend on `plexspaces-actor`, which implements them.

use async_trait::async_trait;
use plexspaces_common::RequestContext;
use plexspaces_proto::common::v1::Message;
use std::sync::Arc;

use crate::{ActorId, SpawnedActorRef, MessageSender};

// ─────────────────────────────────────────────────────────────────────────────
// Send errors
// ─────────────────────────────────────────────────────────────────────────────

/// Why [`ActorService::send`] failed.
///
/// A sender that acts on the answer (the reminder dispatcher retires a reminder whose actor is
/// gone, and retries an unreachable one) needs the kind, not a rendered text.
#[derive(Debug, thiserror::Error)]
pub enum ActorSendError {
    /// The target actor does not exist in the caller's scope.
    #[error("{0}")]
    NotFound(String),

    /// The target or the route to it is temporarily unreachable; a retry can succeed.
    #[error("{0}")]
    Unavailable(String),

    /// Any other failure.
    #[error("{0}")]
    Failed(String),
}

impl ActorSendError {
    /// The proto code of the failure.
    pub fn code(&self) -> plexspaces_proto::actor::v1::ActorSendErrorCode {
        use plexspaces_proto::actor::v1::ActorSendErrorCode;
        match self {
            Self::NotFound(_) => ActorSendErrorCode::ActorSendErrorCodeNotFound,
            Self::Unavailable(_) => ActorSendErrorCode::ActorSendErrorCodeUnavailable,
            Self::Failed(_) => ActorSendErrorCode::ActorSendErrorCodeFailed,
        }
    }
}

impl From<String> for ActorSendError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

impl From<&str> for ActorSendError {
    fn from(message: &str) -> Self {
        Self::Failed(message.to_string())
    }
}

impl From<Box<dyn std::error::Error + Send + Sync>> for ActorSendError {
    fn from(error: Box<dyn std::error::Error + Send + Sync>) -> Self {
        Self::Failed(error.to_string())
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ActorService trait
// ─────────────────────────────────────────────────────────────────────────────

/// Trait for actor service operations (spawning, messaging).
///
/// # Purpose
/// Provides a unified interface for actor operations, whether local or remote.
/// Supports canonical `ActorId` strings for location-transparent operations.
///
/// # Architecture
/// Defined here so `plexspaces-journaling` can take it without depending on
/// `plexspaces-actor`; `plexspaces-actor` re-exports it.
#[async_trait]
pub trait ActorService: Send + Sync {
    /// Send a message to an actor (fire-and-forget).
    ///
    /// Returns the message ID on success.
    async fn send(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        message: Message,
    ) -> Result<String, ActorSendError>;

    /// Send a message to an actor and wait for a reply.
    async fn send_and_wait(
        &self,
        _ctx: &RequestContext,
        _actor_id: &str,
        _message: Message,
        _timeout: Option<std::time::Duration>,
    ) -> Result<Message, Box<dyn std::error::Error + Send + Sync>> {
        Err("send_and_wait is not implemented".into())
    }

    /// Spawn a new actor (local or remote).
    ///
    /// Returns a lightweight [`SpawnedActorRef`] for the spawned actor.
    async fn spawn_actor(
        &self,
        ctx: &RequestContext,
        spec: &plexspaces_proto::actor::v1::ActorSpawnSpec,
    ) -> Result<SpawnedActorRef, Box<dyn std::error::Error + Send + Sync>>;

    /// Create a ShardGroup (data-parallel worker pool).
    async fn create_shard_group(
        &self,
        _ctx: &RequestContext,
        _req: plexspaces_proto::actor::v1::CreateShardGroupRequest,
    ) -> Result<
        plexspaces_proto::actor::v1::CreateShardGroupResponse,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        Err("create_shard_group is not implemented".into())
    }

    /// Bulk update ShardGroup.
    async fn bulk_update_shard_group(
        &self,
        _ctx: &RequestContext,
        _req: plexspaces_proto::actor::v1::BulkUpdateShardGroupRequest,
    ) -> Result<
        plexspaces_proto::actor::v1::BulkUpdateShardGroupResponse,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        Err("bulk_update_shard_group is not implemented".into())
    }

    /// Map over ShardGroup.
    async fn map_shard_group(
        &self,
        _ctx: &RequestContext,
        _req: plexspaces_proto::actor::v1::MapShardGroupRequest,
    ) -> Result<
        plexspaces_proto::actor::v1::MapShardGroupResponse,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        Err("map_shard_group is not implemented".into())
    }

    /// Scatter-gather query.
    async fn scatter_gather(
        &self,
        _ctx: &RequestContext,
        _req: plexspaces_proto::actor::v1::ScatterGatherRequest,
    ) -> Result<
        plexspaces_proto::actor::v1::ScatterGatherResponse,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        Err("scatter_gather is not implemented".into())
    }

    /// Broadcast a message to all shards in a group.
    async fn broadcast_shard_group(
        &self,
        _ctx: &RequestContext,
        _req: plexspaces_proto::actor::v1::BroadcastShardGroupRequest,
    ) -> Result<
        plexspaces_proto::actor::v1::BroadcastShardGroupResponse,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        Err("broadcast_shard_group is not implemented".into())
    }

    /// Reduce shard responses.
    async fn reduce_shard_group(
        &self,
        _ctx: &RequestContext,
        _req: plexspaces_proto::actor::v1::ReduceShardGroupRequest,
    ) -> Result<
        plexspaces_proto::actor::v1::ReduceShardGroupResponse,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        Err("reduce_shard_group is not implemented".into())
    }

    /// All-reduce shard responses and fan the reduced value back out.
    async fn all_reduce_shard_group(
        &self,
        _ctx: &RequestContext,
        _req: plexspaces_proto::actor::v1::AllReduceShardGroupRequest,
    ) -> Result<
        plexspaces_proto::actor::v1::AllReduceShardGroupResponse,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        Err("all_reduce_shard_group is not implemented".into())
    }

    /// Synchronize a shard group at a framework barrier round.
    async fn barrier_shard_group(
        &self,
        _ctx: &RequestContext,
        _req: plexspaces_proto::actor::v1::BarrierShardGroupRequest,
    ) -> Result<
        plexspaces_proto::actor::v1::BarrierShardGroupResponse,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        Err("barrier_shard_group is not implemented".into())
    }

    /// Spawn multiple actors.
    async fn spawn_actors(
        &self,
        _ctx: &RequestContext,
        _req: plexspaces_proto::actor::v1::SpawnActorsRequest,
    ) -> Result<
        plexspaces_proto::actor::v1::SpawnActorsResponse,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        Err("spawn_actors is not implemented".into())
    }

    /// Establish a monitor on the node that hosts `actor_id`.
    async fn monitor_actor(
        &self,
        _ctx: &RequestContext,
        _actor_id: &str,
        _supervisor_id: &str,
        _supervisor_callback: &str,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        Err("monitor_actor is not implemented".into())
    }

    /// Cancel a monitor.
    async fn demonitor_actor(
        &self,
        _ctx: &RequestContext,
        _actor_id: &str,
        _supervisor_id: &str,
        _monitor_ref: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Err("demonitor_actor is not implemented".into())
    }

    /// Ask the node that hosts `actor_id` to record its half of a link to `linked_actor_id`
    /// (the internal `PeerLinkActor` call).
    async fn peer_link_actor(
        &self,
        _ctx: &RequestContext,
        _actor_id: &str,
        _linked_actor_id: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Err("peer_link_actor is not implemented".into())
    }

    /// Ask the node that hosts `actor_id` to remove its half of a link to `linked_actor_id`
    /// (the internal `PeerUnlinkActor` call).
    async fn peer_unlink_actor(
        &self,
        _ctx: &RequestContext,
        _actor_id: &str,
        _linked_actor_id: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Err("peer_unlink_actor is not implemented".into())
    }

    /// Deliver the end of `actor_id` to `supervisor_id` on the node that hosts it (the internal
    /// `NotifyActorDown` call): a link `__EXIT__` when `is_link_signal`, otherwise the `__DOWN__`
    /// of the monitor `monitor_ref`. The receiving node accepts it only for a recorded link or
    /// monitor, so it is the one way a control signal crosses nodes.
    async fn notify_actor_down(
        &self,
        _ctx: &RequestContext,
        _supervisor_id: &str,
        _actor_id: &str,
        _reason: &str,
        _monitor_ref: &str,
        _is_link_signal: bool,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Err("notify_actor_down is not implemented".into())
    }

    /// Remove all shard groups of the caller's tenant (from `ctx`) in the given namespace.
    ///
    /// Called during application undeploy to prevent stale group registrations
    /// from blocking re-deployment. Groups of other tenants or namespaces are untouched.
    /// Shard actors are stopped best-effort — they may already be down.
    async fn purge_shard_groups_for_namespace(
        &self,
        _ctx: &RequestContext,
        _namespace: &str,
    ) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
        Ok(0)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ActorFactory trait
// ─────────────────────────────────────────────────────────────────────────────

/// Why an [`ActorFactory`] call failed.
///
/// A caller that acts on the answer (a deploy answers RESOURCE_EXHAUSTED for a cap, a supervisor
/// start fails a child with a fixed reason) needs the kind, not a rendered text.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ActorFactoryError {
    /// No behavior class of this name is registered in the caller's scope; fix the spec or
    /// register the class, a retry cannot succeed.
    #[error("Behavior class '{0}' is not registered. Register it in the BehaviorRegistry first")]
    ClassNotRegistered(String),

    /// The tenant's actor cap refused a new actor; the text is a fixed constant.
    #[error("{0}")]
    LimitReached(&'static str),

    /// The caller's tenant or namespace may not touch the actor or spec; the text names no
    /// other tenant's data.
    #[error("{0}")]
    ScopeViolation(String),

    /// The actor is not registered: a stop finds it already gone.
    #[error("Actor not found: {0}")]
    NotFound(String),

    /// Any other failure (storage, mailbox, start); the text is for logs, not for callers.
    #[error("{0}")]
    Other(String),
}

impl From<String> for ActorFactoryError {
    fn from(text: String) -> Self {
        Self::Other(text)
    }
}

impl From<&str> for ActorFactoryError {
    fn from(text: &str) -> Self {
        Self::Other(text.to_string())
    }
}

/// Trait for spawning and activating actors.
///
/// # Purpose
/// Allows components like `VirtualActorManager` and the node's `ReminderService` to spawn,
/// activate and stop actors without depending on Node directly.
///
/// # Architecture
/// Defined here so `plexspaces-journaling` can take it without depending on
/// `plexspaces-actor`; the implementation (`ActorFactoryImpl`) lives in
/// `plexspaces-actor`, which also re-exports the trait.
#[async_trait]
pub trait ActorFactory: Send + Sync {
    /// Activate a virtual actor of the tenant in `ctx` (start it if not already started).
    ///
    /// Only that tenant's registrations are consulted, so a tenant cannot activate another
    /// tenant's virtual actor.
    async fn activate_virtual_actor(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> Result<(), ActorFactoryError>;

    /// Spawn a new actor locally.
    ///
    /// Returns `Arc<dyn MessageSender>` for the spawned actor.
    async fn spawn_actor(
        &self,
        ctx: &RequestContext,
        spec: &plexspaces_proto::actor::v1::ActorSpawnSpec,
        facets: Vec<Box<dyn plexspaces_facet::Facet>>,
    ) -> Result<Arc<dyn MessageSender>, ActorFactoryError>;

    /// Stop an actor.
    async fn stop_actor(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> Result<(), ActorFactoryError>;
}
