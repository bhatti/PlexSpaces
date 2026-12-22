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

//! The `GetActorStates` RPC: the lifecycle state of many actors in one request.

use futures::StreamExt;
use std::collections::HashMap;
use tonic::{Request, Response, Status};

use plexspaces_actor::{ActorId, ActorRegistry, RequestContext};
use plexspaces_proto::actor::v1::{ActorState, GetActorStatesRequest, GetActorStatesResponse};

use super::service::ActorServiceImpl;
use plexspaces_actor::grpc_request_context::authorize;

/// How many actor lookups one `GetActorStates` request runs at once; bounds the load a single
/// request can put on the registry.
const ACTOR_STATES_CONCURRENCY: usize = 32;

/// The ids of `actor_ids` that parse as canonical actor ids, paired with their parsed form.
///
/// A malformed id cannot name a live actor, so it is left out of the answer (the caller
/// treats an absent actor as not active) instead of failing the ids that are fine.
fn parse_actor_ids(actor_ids: &[String]) -> Vec<(String, ActorId)> {
    let mut valid = Vec::with_capacity(actor_ids.len());
    let mut malformed = 0u64;
    for id in actor_ids {
        match ActorId::from_canonical(id) {
            Ok(actor_id) => valid.push((id.clone(), actor_id)),
            Err(_) => malformed += 1,
        }
    }
    if malformed > 0 {
        metrics::counter!("plexspaces_actor_states_malformed_ids_total").increment(malformed);
        if tracing::enabled!(tracing::Level::WARN) {
            tracing::warn!(
                count = malformed,
                "GetActorStates: skipped malformed actor ids"
            );
        }
    }
    valid
}

/// The state of one actor: its own state handle if it has one, else inactive when registered
/// and terminated when not.
async fn actor_state_of(registry: &ActorRegistry, ctx: &RequestContext, actor_id: &ActorId) -> i32 {
    // Use the actor's local_state_handle (via ActorRegistry::get_actor_state) for
    // authoritative state, falling back to registration status.
    if let Some(proto_state) = registry.get_actor_state(ctx, actor_id).await {
        proto_state as i32
    } else if registry.is_actor_registered(ctx, actor_id).await {
        ActorState::ActorStateInactive as i32
    } else {
        ActorState::ActorStateTerminated as i32
    }
}

impl ActorServiceImpl {
    pub(super) async fn get_actor_states_rpc(
        &self,
        request: Request<GetActorStatesRequest>,
    ) -> Result<Response<GetActorStatesResponse>, Status> {
        self.check_accepting_requests().await?;
        let ctx = self
            .caller_context(
                request.metadata(),
                request.extensions(),
                &Default::default(),
            )
            .await?;
        let req = request.into_inner();
        if req.actor_ids.len() > plexspaces_actor::MAX_ACTOR_STATES_PER_REQUEST {
            return Err(Status::invalid_argument(format!(
                "GetActorStates accepts at most {} actor ids, got {}",
                plexspaces_actor::MAX_ACTOR_STATES_PER_REQUEST,
                req.actor_ids.len()
            )));
        }
        let registry = self.get_actor_registry().await;

        let valid = parse_actor_ids(&req.actor_ids);
        // The lookups below are scoped by tenant only, so every id's own namespace must be
        // covered: one refused id refuses the whole request (no partial answer reveals which).
        for (_, actor_id) in &valid {
            authorize(&ctx, actor_id.namespace())?;
        }

        let states: HashMap<String, i32> = futures::stream::iter(valid)
            .map(|(actor_id_str, actor_id)| {
                let registry = registry.clone();
                let ctx = ctx.clone();
                async move {
                    (
                        actor_id_str,
                        actor_state_of(&registry, &ctx, &actor_id).await,
                    )
                }
            })
            .buffer_unordered(ACTOR_STATES_CONCURRENCY)
            .collect()
            .await;

        Ok(Response::new(GetActorStatesResponse {
            request_id: req.request_id.clone(),
            states,
        }))
    }
}
