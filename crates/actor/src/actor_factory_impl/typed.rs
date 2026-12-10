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

//! Typed spawn helpers that return `GenServerRef`, `FsmRef`, `EventRef` and `WorkflowRef`.

use std::collections::HashMap;
use std::sync::Arc;

use super::factory::ActorFactoryImpl;
use crate::{ActorId, ActorRef, RequestContext, RequestContextExt};

impl ActorFactoryImpl {
    /// Spawn a workflow actor and return a WorkflowRef.
    ///
    /// ## Example
    /// ```ignore
    /// let workflow: WorkflowRef = factory.spawn_workflow(
    ///     &ctx,
    ///     "approval-workflow-123",
    ///     workflow_behavior,
    ///     vec![Box::new(DurabilityFacet::new(...))],
    /// ).await?;
    ///
    /// let result: Output = workflow.run(&input).await?;
    /// workflow.signal("approve", &data).await?;
    /// ```
    pub async fn spawn_workflow<B>(
        &self,
        ctx: &RequestContext,
        actor_id: impl Into<ActorId>,
        behavior: B,
        facets: Vec<Box<dyn plexspaces_facet::Facet>>,
    ) -> Result<crate::WorkflowRef, crate::WorkflowRefError>
    where
        B: crate::Actor + Send + 'static,
    {
        let actor_ref = self
            .spawn_behavior(ctx, actor_id, behavior, facets)
            .await
            .map_err(|e| crate::WorkflowRefError::Spawn(e.to_string()))?;
        Ok(crate::WorkflowRef::new(actor_ref))
    }

    /// Spawn a GenServer actor and return a GenServerRef.
    ///
    /// ## Example
    /// ```ignore
    /// let server: GenServerRef = factory.spawn_gen_server(
    ///     &ctx,
    ///     "entity-extractor",
    ///     ExtractorBehavior::new(),
    ///     vec![],
    /// ).await?;
    ///
    /// let result: Response = server.call("extract", &request).await?;
    /// ```
    pub async fn spawn_gen_server<B>(
        &self,
        ctx: &RequestContext,
        actor_id: impl Into<ActorId>,
        behavior: B,
        facets: Vec<Box<dyn plexspaces_facet::Facet>>,
    ) -> Result<crate::GenServerRef, crate::GenServerError>
    where
        B: crate::Actor + Send + 'static,
    {
        let actor_ref = self
            .spawn_behavior(ctx, actor_id, behavior, facets)
            .await
            .map_err(|e| crate::GenServerError::Spawn(e.to_string()))?;
        Ok(crate::GenServerRef::new(actor_ref))
    }

    /// Spawn an FSM actor and return an FsmRef.
    ///
    /// ## Example
    /// ```ignore
    /// let fsm: FsmRef = factory.spawn_fsm(
    ///     &ctx,
    ///     "order-workflow-123",
    ///     OrderStateMachine::new(),
    ///     vec![Box::new(TimerFacet::new(...))],
    /// ).await?;
    ///
    /// fsm.transition("submit", &order).await?;
    /// let state: OrderState = fsm.query_state().await?;
    /// ```
    pub async fn spawn_fsm<B>(
        &self,
        ctx: &RequestContext,
        actor_id: impl Into<ActorId>,
        behavior: B,
        facets: Vec<Box<dyn plexspaces_facet::Facet>>,
    ) -> Result<crate::FsmRef, crate::FsmError>
    where
        B: crate::Actor + Send + 'static,
    {
        let actor_ref = self
            .spawn_behavior(ctx, actor_id, behavior, facets)
            .await
            .map_err(|e| crate::FsmError::Spawn(e.to_string()))?;
        Ok(crate::FsmRef::new(actor_ref))
    }

    /// Spawn a GenEvent actor and return an EventRef.
    ///
    /// ## Example
    /// ```ignore
    /// let logger: EventRef = factory.spawn_event(
    ///     &ctx,
    ///     "audit-logger",
    ///     AuditLoggerBehavior::new(),
    ///     vec![],
    /// ).await?;
    ///
    /// logger.emit("user_login", &event).await?;
    /// ```
    pub async fn spawn_event<B>(
        &self,
        ctx: &RequestContext,
        actor_id: impl Into<ActorId>,
        behavior: B,
        facets: Vec<Box<dyn plexspaces_facet::Facet>>,
    ) -> Result<crate::EventRef, crate::EventError>
    where
        B: crate::Actor + Send + 'static,
    {
        let actor_ref = self
            .spawn_behavior(ctx, actor_id, behavior, facets)
            .await
            .map_err(|e| crate::EventError::Spawn(e.to_string()))?;
        Ok(crate::EventRef::new(actor_ref))
    }

    /// Internal helper to spawn a behavior and return ActorRef.
    ///
    /// Reuses `spawn_built_actor_impl` (same code path as `spawn_actor`).
    /// Returns ActorRef directly from spawn_built_actor_impl.
    async fn spawn_behavior<B>(
        &self,
        ctx: &RequestContext,
        actor_id: impl Into<ActorId>,
        behavior: B,
        facets: Vec<Box<dyn plexspaces_facet::Facet>>,
    ) -> Result<ActorRef, plexspaces_service_traits::ActorFactoryError>
    where
        B: crate::Actor + Send + 'static,
    {
        use crate::ActorBuilder;

        let actor_id: ActorId = actor_id.into();

        // Get behavior type for logging/tracking
        let behavior_type = behavior.behavior_type();
        let actor_type = behavior_type.actor_type_slug();

        let registry = self
            .service_locator
            .actor_registry()
            .await
            .ok_or_else(|| "ActorRegistry not found in ServiceLocator".to_string())?;

        // Build actor with the provided behavior
        let actor = ActorBuilder::new(Box::new(behavior))
            .with_name(actor_id.name().to_string())
            .with_namespace(ctx.namespace().to_string())
            .with_tenant_id(ctx.tenant_id().to_string())
            .build(self.service_locator.clone(), registry.local_node_id())
            .await
            .map_err(|e| format!("Failed to build actor: {}", e))?;

        // Use spawn_built_actor_impl - returns ActorRef directly
        self.spawn_built_actor_impl(
            ctx,
            Arc::new(actor),
            actor_type.to_string(),
            HashMap::new(),
            facets,
        )
        .await
    }
}
