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

//! Best-effort object registry registration of actors.

use super::factory::{ActorFactoryImpl, FactoryError};
use crate::{ActorId, RequestContext, RequestContextExt};

impl ActorFactoryImpl {
    /// Register the actor in the object registry if the service is available.
    ///
    /// Silently skips when no object registry is configured.  Returns `Err` only
    /// when `enforce_unique=true` and another live instance holds the same alias.
    pub(super) async fn maybe_register_actor_in_object_registry(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        actor_type: &str,
        namespace: &str,
        enforce_unique: bool,
    ) -> Result<(), FactoryError> {
        let Some(obj_registry) = self.service_locator.get_object_registry().await else {
            return Ok(());
        };

        let grpc_address = self
            .service_locator
            .get_node_config()
            .await
            .map(|c| plexspaces_common::advertised_grpc_address(&c))
            .unwrap_or_default();

        // tenant-source: the caller's verified tenant and the namespace the actor registers in.
        let reg_ctx =
            RequestContext::new_without_auth(ctx.tenant_id().to_string(), namespace.to_string());

        use crate::actor_context::RegisterResult;
        use crate::object_registrations::{register_actor, RegisterActorParams};
        match register_actor(
            &obj_registry,
            &reg_ctx,
            RegisterActorParams {
                actor_id: actor_id.as_ref(),
                actor_type,
                actor_name: actor_id.name(),
                node_id: actor_id.node_id(),
                grpc_address: &grpc_address,
                enforce_unique,
            },
        )
        .await
        .map_err(|e| FactoryError::Other(e.to_string()))?
        {
            RegisterResult::AlreadyExists {
                object_id,
                grpc_address: existing_addr,
            } => Err(format!(
                "Placement conflict: actor '{}' already active on '{}' (object_id={})",
                actor_id, existing_addr, object_id
            )
            .into()),
            RegisterResult::Registered => Ok(()),
        }
    }
}
