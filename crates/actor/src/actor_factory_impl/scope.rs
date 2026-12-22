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

//! Tenant and namespace scoping of spawn and stop requests.

use super::factory::{ActorFactoryImpl, FactoryError};
use crate::{ActorId, ActorRegistry, RequestContext, RequestContextExt};

/// What a stop request refers to, once the caller is authorized.
pub(super) struct StopTarget {
    /// Namespace the actor lives in.
    pub namespace: String,
    /// Whether the actor is registered as running; a virtual actor that is passivated or
    /// crashed is only known by its registration.
    pub running: bool,
}

impl ActorFactoryImpl {
    /// The tenant and namespace an actor spawned with `spawn_spec` on behalf of `ctx` lives in.
    ///
    /// Every request belongs to a tenant, so a caller without one is refused. The caller's tenant
    /// is authoritative: a spec naming a different tenant is a request to create state in
    /// another tenant and is refused, instead of letting the actor's mailbox and its durable
    /// channel be scoped differently. A spec that leaves the tenant empty inherits the caller's.
    /// `namespace` is the already-resolved namespace (spec first, then the caller's), which is
    /// also part of the actor's id.
    pub(super) fn spawn_scope(
        ctx: &RequestContext,
        spawn_spec: &plexspaces_proto::actor::v1::ActorSpawnSpec,
        namespace: &str,
    ) -> Result<RequestContext, FactoryError> {
        let caller = ctx.tenant_id();
        if caller.is_empty() {
            return Err(FactoryError::ScopeViolation(
                "Tenant isolation violation: spawning an actor requires a caller tenant".into(),
            ));
        }
        let requested = spawn_spec.tenant_id.as_str();
        if !requested.is_empty() && requested != caller {
            return Err(FactoryError::ScopeViolation(format!(
                "Tenant isolation violation: caller tenant '{caller}' cannot spawn an actor in a different tenant"
            )));
        }
        // tenant-source: the caller's verified tenant (checked above against the spec's tenant).
        Ok(RequestContext::new_without_auth(
            caller.to_string(),
            namespace.to_string(),
        ))
    }

    /// Refuses a caller whose tenant or namespace differs from the actor's; an empty caller
    /// namespace skips the namespace check.
    pub(super) fn validate_actor_scope(
        ctx: &RequestContext,
        actor_id: &ActorId,
        actor_tenant_id: &str,
        actor_namespace: &str,
    ) -> Result<(), FactoryError> {
        let caller_tenant = ctx.tenant_id();
        if caller_tenant.is_empty() {
            return Err(FactoryError::ScopeViolation(format!(
                "Tenant isolation violation: a caller without a tenant cannot access actor '{actor_id}'"
            )));
        }
        if caller_tenant != actor_tenant_id {
            return Err(FactoryError::ScopeViolation(format!(
                "Tenant isolation violation: caller tenant '{}' cannot access actor '{}'",
                caller_tenant, actor_id
            )));
        }

        let caller_namespace = ctx.namespace();
        if !caller_namespace.is_empty() && caller_namespace != actor_namespace {
            return Err(FactoryError::ScopeViolation(format!(
                "Namespace isolation violation: caller namespace '{}' cannot access actor '{}' in namespace '{}'",
                caller_namespace, actor_id, actor_namespace
            )));
        }

        Ok(())
    }

    /// Checks that the caller may stop `actor_id` and says what there is to stop.
    pub(super) async fn resolve_actor_stop_scope(
        &self,
        registry: &ActorRegistry,
        actor_id: &ActorId,
        ctx: &RequestContext,
    ) -> Result<StopTarget, FactoryError> {
        if let Some(sender) = registry.lookup_actor(ctx, actor_id).await {
            let actor_tenant_id = sender.tenant_id().unwrap_or_default().to_string();
            let actor_namespace = sender.namespace().unwrap_or_default().to_string();
            Self::validate_actor_scope(ctx, actor_id, &actor_tenant_id, &actor_namespace)?;
            return Ok(StopTarget {
                namespace: actor_namespace,
                running: true,
            });
        }

        // A passivated or crashed virtual actor has no sender; its registration carries the
        // scope.
        if let Some(manager) = self.service_locator.virtual_actor_manager().await {
            if let Some(metadata) = manager.resolve_metadata(ctx, actor_id).await {
                Self::validate_actor_scope(
                    ctx,
                    actor_id,
                    metadata.tenant_id(),
                    metadata.namespace(),
                )?;
                return Ok(StopTarget {
                    namespace: metadata.namespace().to_string(),
                    running: false,
                });
            }
        }

        // Typed so a caller can tell an actor that is already gone from a refused stop.
        Err(FactoryError::NotFound(actor_id.to_string()))
    }
}
