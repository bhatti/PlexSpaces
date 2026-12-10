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

//! Spawning a built actor on the local node.

use std::sync::Arc;

use plexspaces_proto::actor::v1::ActorVisibility;

use super::ActorBuilder;
use crate::actor_registry::WatchedActor;
use crate::{ActorRef, RequestContextExt};

impl ActorBuilder {
    /// Builds the actor and starts it on this node, registering it in the node's registry.
    ///
    /// The actor lives in the tenant and namespace of `ctx`. The returned reference is bound to
    /// the actor's mailbox.
    ///
    /// ## Arguments
    /// * `ctx` - RequestContext for tenant isolation (first parameter)
    /// * `service_locator` - ServiceLocator to get the registry and facet manager from
    ///
    /// ## Example
    /// ```rust,ignore
    /// let ctx = RequestContext::new_without_auth("tenant-123".to_string(), "production".to_string());
    /// let actor_ref = ActorBuilder::new(Box::new(MyBehavior))
    ///     .with_name("my-actor")
    ///     .spawn(&ctx, node.service_locator().clone())
    ///     .await?;
    /// ```
    pub async fn spawn(
        mut self,
        ctx: &crate::RequestContext,
        service_locator: Arc<dyn crate::ServiceLocator>,
    ) -> Result<ActorRef, Box<dyn std::error::Error + Send + Sync>> {
        self.spawn_spec.tenant_id = ctx.tenant_id().to_string();
        self.spawn_spec.namespace = ctx.namespace().to_string();
        let visibility = ActorVisibility::try_from(self.spawn_spec.visibility)
            .unwrap_or(ActorVisibility::ActorVisibilityPublic);

        let (registry, facet_manager) = Self::node_services(&service_locator).await?;
        let local_node_id = registry.local_node_id().to_string();

        // The facets are attached once the actor exists with its final id and context. One
        // mailbox `Arc` is shared by the runtime instance and the returned reference.
        let (mut actor, facets) = self
            .build_without_facets(service_locator, &local_node_id)
            .await?;
        let actor_ref = ActorRef::local(
            actor.id().clone(),
            ctx.tenant_id(),
            ctx.namespace(),
            Arc::clone(actor.mailbox()),
            Arc::clone(&registry),
            visibility.clone(),
        );
        Self::attach_facets(&actor, facets).await?;

        // init -> on_activate -> background message loop; registering after start makes the
        // actor visible to discovery and routing only once it runs.
        let join_handle = actor
            .start()
            .await
            .map_err(|e| format!("Failed to start actor: {e}"))?;
        // Stored only once the actor runs, so a failed start leaves no facet entries behind. The
        // spawn counter and active-actor gauge move in the registry when the live sender is
        // registered.
        facet_manager
            .store_facets(
                ctx.tenant_id(),
                actor.id().namespace(),
                actor.id().to_string(),
                actor.facets().clone(),
            )
            .await;
        if let Err(refusal) = actor.register_started(&registry, visibility).await {
            facet_manager
                .remove_facets(ctx.tenant_id(), actor.id().namespace(), actor.id().to_string())
                .await;
            return Err(refusal.into());
        }
        // An actor that ends on its own is torn down by its watcher; without one its registry
        // entry, active-actor gauge and facets would leak.
        registry
            .watch_actor_termination(WatchedActor {
                scope: ctx.clone(),
                actor_id: actor.id().clone(),
                join_handle,
                exit_reason: actor.exit_reason(),
            })
            .await;
        Ok(actor_ref)
    }

    /// The node services a spawn needs: the actor registry and the facet manager.
    async fn node_services(
        service_locator: &Arc<dyn crate::ServiceLocator>,
    ) -> Result<
        (Arc<crate::ActorRegistry>, Arc<plexspaces_facet::FacetManager>),
        Box<dyn std::error::Error + Send + Sync>,
    > {
        let registry = service_locator.actor_registry().await.ok_or_else(|| {
            "ActorRegistry not found in ServiceLocator. Ensure Node::start() has been called."
                .to_string()
        })?;
        let facet_manager = service_locator
            .get_facet_manager()
            .await
            .ok_or_else(|| "FacetManager not found in ServiceLocator".to_string())?
            .inner_clone();
        Ok((registry, facet_manager))
    }
}
