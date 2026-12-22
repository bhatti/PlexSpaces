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

//! Monitor and link RPCs: `MonitorActor`, `DemonitorActor`, `NotifyActorDown`, `LinkActor` and
//! `UnlinkActor`. They map the registry's errors to gRPC codes the same way.

use tonic::{Request, Response, Status};

use plexspaces_actor::{ActorId, RequestContext};
use plexspaces_proto::actor::v1::{
    ActorDownNotification, DemonitorActorRequest, LinkActorRequest, LinkActorResponse,
    MonitorActorRequest, MonitorActorResponse, UnlinkActorRequest, UnlinkActorResponse,
};
use plexspaces_proto::common::v1::Empty;

use super::service::ActorServiceImpl;
use super::supervision;
use plexspaces_actor::grpc_request_context::authorize;

/// Why a link `__EXIT__` is refused: no link of the two actors was recorded on this node.
const NOT_LINKED: &str = "the actors are not linked";

/// Why a `__DOWN__` is refused: this node issued no monitor it answers.
const NOT_MONITORED: &str = "the actor is not monitored";

/// Authorizes the namespace of every operand of a link or monitor operation.
///
/// Decision: this runs before the registry call. The registry's operand scope check only
/// looks at local operands and is skipped for internal contexts, so it is not an authorization
/// of the caller; and a link or monitor in a namespace the caller cannot reach would otherwise
/// be created (or refused with a different error than a missing actor).
fn authorize_operands(ctx: &RequestContext, operands: &[&ActorId]) -> Result<(), Status> {
    operands
        .iter()
        .try_for_each(|operand| authorize(ctx, operand.namespace()))
}

impl ActorServiceImpl {
    pub(super) async fn monitor_actor_rpc(
        &self,
        request: Request<MonitorActorRequest>,
    ) -> Result<Response<MonitorActorResponse>, Status> {
        self.check_accepting_requests().await?;
        let routing_ctx = self
            .caller_context(
                request.metadata(),
                request.extensions(),
                &Default::default(),
            )
            .await?;

        let req = request.into_inner();

        let target_id = self.parse_canonical_actor_id(&req.actor_id)?;
        let supervisor_id = self
            .parse_canonical_actor_id(&req.supervisor_id)
            .map_err(|_| Status::invalid_argument("Invalid supervisor_id"))?;
        authorize_operands(&routing_ctx, &[&target_id, &supervisor_id])?;

        let registry = self.get_actor_registry().await;

        let monitor_ref = registry
            .monitor(&routing_ctx, &target_id, &supervisor_id)
            .await
            .map_err(Status::from)?;

        Ok(Response::new(MonitorActorResponse {
            request_id: req.request_id.clone(),
            monitor_ref,
        }))
    }

    pub(super) async fn demonitor_actor_rpc(
        &self,
        request: Request<DemonitorActorRequest>,
    ) -> Result<Response<Empty>, Status> {
        self.check_accepting_requests().await?;
        let routing_ctx = self
            .caller_context(
                request.metadata(),
                request.extensions(),
                &Default::default(),
            )
            .await?;
        let req = request.into_inner();

        let target_id = self.parse_canonical_actor_id(&req.actor_id)?;
        let supervisor_id = self
            .parse_canonical_actor_id(&req.supervisor_id)
            .map_err(|_| Status::invalid_argument("Invalid supervisor_id"))?;
        authorize_operands(&routing_ctx, &[&target_id, &supervisor_id])?;

        let registry = self.get_actor_registry().await;
        let monitors = registry
            .actor_monitor()
            .get_monitors(&routing_ctx, &target_id)
            .await;
        if let Some(link) = monitors.iter().find(|l| l.monitor_ref == req.monitor_ref) {
            if link.monitoring_actor_id != supervisor_id {
                return Err(Status::permission_denied(
                    "monitor_ref is not owned by supervisor_id",
                ));
            }
        }

        registry
            .demonitor(&routing_ctx, &target_id, &supervisor_id, &req.monitor_ref)
            .await
            .map_err(Status::from)?;

        Ok(Response::new(Empty {}))
    }

    pub(super) async fn notify_actor_down_rpc(
        &self,
        request: Request<ActorDownNotification>,
    ) -> Result<Response<Empty>, Status> {
        self.check_accepting_requests().await?;
        let (metadata, extensions, req) = request.into_parts();

        let supervisor_id = self
            .parse_canonical_actor_id(&req.supervisor_id)
            .map_err(|_| Status::invalid_argument("Invalid supervisor_id"))?;
        let terminated_id = self
            .parse_canonical_actor_id(&req.actor_id)
            .map_err(|_| Status::invalid_argument("Invalid actor_id"))?;

        let routing_ctx = self
            .caller_context(&metadata, &extensions, &Default::default())
            .await?;
        authorize_operands(&routing_ctx, &[&supervisor_id, &terminated_id])?;

        let registry = self.get_actor_registry().await;
        let signal = supervision::down_or_exit_signal(&req, &terminated_id);
        let Some(message) = signal else {
            // A normal or shutdown exit does not propagate over links.
            return Ok(Response::new(Empty {}));
        };
        // An exit signal comes only from a peer this node linked the actor to: without a link
        // any caller of the namespace could kill the actor with a forged `__EXIT__`.
        if req.is_link_signal
            && !registry
                .get_links(&routing_ctx, &supervisor_id)
                .await
                .contains(&terminated_id)
        {
            return Err(Status::failed_precondition(NOT_LINKED));
        }
        // A DOWN comes only for a monitor this node issued, and answers it once.
        if !req.is_link_signal
            && !registry.actor_monitor().forget_outgoing_monitor(
                &routing_ctx,
                &supervisor_id,
                &terminated_id,
                &req.monitor_ref,
            )
        {
            return Err(Status::failed_precondition(NOT_MONITORED));
        }
        // A link EXIT is delivered like any exit signal: the linked actor either traps it or
        // terminates, and its termination watcher then notifies its own monitors and links.
        // Validated above, so it may use the framework path that `tell` closes to callers.
        registry
            .tell_framework(&routing_ctx, &supervisor_id, message)
            .await
            .map_err(Status::from)?;

        Ok(Response::new(Empty {}))
    }

    pub(super) async fn link_actor_rpc(
        &self,
        request: Request<LinkActorRequest>,
    ) -> Result<Response<LinkActorResponse>, Status> {
        self.check_accepting_requests().await?;
        let routing_ctx = self
            .caller_context(
                request.metadata(),
                request.extensions(),
                &Default::default(),
            )
            .await?;
        let req = request.into_inner();
        let (a, b) = self.authorized_operands(&routing_ctx, &req.actor_id, &req.linked_actor_id)?;
        self.get_actor_registry()
            .await
            .link(&routing_ctx, &a, &b)
            .await
            .map_err(Status::from)?;
        Ok(Response::new(LinkActorResponse {
            request_id: req.request_id,
            success: true,
        }))
    }

    /// The peer half of a link another node issued: records this node's half and calls nobody
    /// back. Node-to-node only (the auth policy refuses user tokens).
    pub(super) async fn peer_link_actor_rpc(
        &self,
        request: Request<LinkActorRequest>,
    ) -> Result<Response<LinkActorResponse>, Status> {
        self.check_accepting_requests().await?;
        let routing_ctx = self
            .caller_context(
                request.metadata(),
                request.extensions(),
                &Default::default(),
            )
            .await?;
        let req = request.into_inner();
        let (a, b) = self.authorized_operands(&routing_ctx, &req.actor_id, &req.linked_actor_id)?;
        self.get_actor_registry()
            .await
            .link_from_peer(&routing_ctx, &a, &b)
            .await
            .map_err(Status::from)?;
        Ok(Response::new(LinkActorResponse {
            request_id: req.request_id,
            success: true,
        }))
    }

    pub(super) async fn unlink_actor_rpc(
        &self,
        request: Request<UnlinkActorRequest>,
    ) -> Result<Response<UnlinkActorResponse>, Status> {
        self.check_accepting_requests().await?;
        let routing_ctx = self
            .caller_context(
                request.metadata(),
                request.extensions(),
                &Default::default(),
            )
            .await?;
        let req = request.into_inner();
        let (a, b) = self.authorized_operands(&routing_ctx, &req.actor_id, &req.linked_actor_id)?;
        self.get_actor_registry()
            .await
            .unlink(&routing_ctx, &a, &b)
            .await
            .map_err(Status::from)?;
        Ok(Response::new(UnlinkActorResponse {
            request_id: req.request_id,
            success: true,
        }))
    }

    /// The peer half of an unlink another node issued (see [`Self::peer_link_actor_rpc`]).
    pub(super) async fn peer_unlink_actor_rpc(
        &self,
        request: Request<UnlinkActorRequest>,
    ) -> Result<Response<UnlinkActorResponse>, Status> {
        self.check_accepting_requests().await?;
        let routing_ctx = self
            .caller_context(
                request.metadata(),
                request.extensions(),
                &Default::default(),
            )
            .await?;
        let req = request.into_inner();
        let (a, b) = self.authorized_operands(&routing_ctx, &req.actor_id, &req.linked_actor_id)?;
        self.get_actor_registry()
            .await
            .unlink_from_peer(&routing_ctx, &a, &b)
            .await
            .map_err(Status::from)?;
        Ok(Response::new(UnlinkActorResponse {
            request_id: req.request_id,
            success: true,
        }))
    }

    /// Parses the two operands of a link or unlink and authorizes their namespaces.
    fn authorized_operands(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        linked_actor_id: &str,
    ) -> Result<(ActorId, ActorId), Status> {
        let a = self.parse_canonical_actor_id(actor_id)?;
        let b = self.parse_canonical_actor_id(linked_actor_id)?;
        authorize_operands(ctx, &[&a, &b])?;
        Ok((a, b))
    }
}
