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

//! Workflow spawning utilities
//!
//! ## Example
//! ```ignore
//! use plexspaces_workflow::{spawn_workflow, WorkflowRef};
//!
//! let workflow: WorkflowRef = spawn_workflow(
//!     &ctx,
//!     "workflow-123",
//!     MyWorkflow::new(),
//!     vec![],
//!     service_locator.clone(),
//! ).await?;
//!
//! let result: Output = workflow.run(&input).await?;
//! ```

use crate::runner::WorkflowRunner;
use crate::workflow_actor::WorkflowControlActor;
use crate::WorkflowError;
use plexspaces_actor::{ActorBuilder, ActorRef, WorkflowRef};
use plexspaces_actor::{RequestContext, RequestContextExt, ServiceLocator as ServiceLocatorTrait};
use std::sync::Arc;

/// Spawn a workflow actor and return a WorkflowRef for interacting with it.
///
/// Delegates to the framework-owned actor spawn path and returns a typed workflow reference.
///
/// ## Example
/// ```ignore
/// use plexspaces_workflow::{spawn_workflow, WorkflowRef};
///
/// let workflow: WorkflowRef = spawn_workflow(
///     &ctx,
///     "approval-workflow-123",
///     ApprovalWorkflow::new(),
///     vec![Box::new(DurabilityFacet::new(...))],
///     service_locator.clone(),
/// ).await?;
///
/// let result: ApprovalResult = workflow.run(&request).await?;
/// workflow.signal("approve", &approval_data).await?;
/// ```
pub async fn spawn_workflow<B>(
    ctx: &RequestContext,
    workflow_name: impl Into<String>,
    behavior: B,
    facets: Vec<Box<dyn plexspaces_facet::Facet>>,
    service_locator: Arc<dyn ServiceLocatorTrait>,
) -> Result<WorkflowRef, WorkflowError>
where
    B: plexspaces_actor::actor_types::Actor + Send + 'static,
{
    let mut builder = ActorBuilder::new(Box::new(behavior))
        .with_name(workflow_name.into())
        .with_namespace(ctx.namespace().to_string());
    for facet in facets {
        builder = builder.with_facet(facet);
    }

    let actor_ref = builder
        .spawn(ctx, service_locator)
        .await
        .map_err(|e| WorkflowError::Execution(e.to_string()))?;

    Ok(WorkflowRef::new(actor_ref))
}

/// Spawn a [`WorkflowControlActor`] named `name` in the tenant and namespace of `ctx`.
///
/// The actor works only in that scope: its requests carry no scope and every operation runs
/// with `ctx`. The caller supplies the node's runner (`node.workflow_runner()`), so the
/// executions the actor starts are owned, heartbeated and released by that node.
///
/// ## Example
/// ```ignore
/// let runner = node.workflow_runner().expect("the node is started");
/// let control = spawn_workflow_control(&ctx, node.service_locator(), "workflow-control", runner)
///     .await?;
/// let request = json!({"query": {"executionId": id}});
/// let reply = control.ask(&ctx, call_message(request), Duration::from_secs(5)).await?;
/// ```
///
/// # Errors
/// `Execution` when the framework cannot spawn the actor (for example the name is taken).
pub async fn spawn_workflow_control(
    ctx: &RequestContext,
    service_locator: Arc<dyn ServiceLocatorTrait>,
    name: impl Into<String>,
    runner: WorkflowRunner,
) -> Result<ActorRef, WorkflowError> {
    ActorBuilder::new(Box::new(WorkflowControlActor::new(ctx.clone(), runner)))
        .with_name(name.into())
        .with_namespace(ctx.namespace().to_string())
        .spawn(ctx, service_locator)
        .await
        .map_err(|e| WorkflowError::Execution(e.to_string()))
}
