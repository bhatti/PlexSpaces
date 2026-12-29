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

use super::ActorBuilder;
use crate::{ActorRef, RequestContextExt};

impl ActorBuilder {
    /// Builds the actor and spawns it on this node through the node's actor factory.
    ///
    /// The actor lives in the tenant and namespace of `ctx`. The returned reference is bound to
    /// the actor's mailbox. A `virtual_actor` facet makes the factory register the actor lazily
    /// (or eagerly, per its activation strategy) instead of starting it here, so builder, SDK and
    /// spec spawns share one path.
    ///
    /// `service_locator` supplies the factory and registry.
    ///
    /// # Examples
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

        let registry = service_locator.actor_registry().await.ok_or_else(|| {
            "ActorRegistry not found in ServiceLocator. Ensure Node::start() has been called."
                .to_string()
        })?;
        let factory = service_locator.actor_factory_impl().await.ok_or_else(|| {
            "ActorFactoryImpl not found in ServiceLocator. Ensure Node::start() has been called."
                .to_string()
        })?;
        let actor_type = self
            .spawn_spec
            .identity
            .as_ref()
            .map(|identity| identity.actor_type.clone())
            .unwrap_or_default();
        let labels = self.spawn_spec.labels.clone();
        let visibility = crate::actor_factory_impl::spec_visibility(self.spawn_spec.visibility);

        // The factory attaches the facets once the actor has its final id and context.
        let (actor, facets) = self
            .build_without_facets(service_locator, registry.local_node_id())
            .await?;
        factory
            .spawn_built_actor_impl(ctx, Arc::new(actor), actor_type, labels, visibility, facets)
            .await
            .map_err(|e| e.to_string().into())
    }
}
