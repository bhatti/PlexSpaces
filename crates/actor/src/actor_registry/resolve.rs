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

//! Resolution of flexible target strings (canonical, `type:name`, bare type) into canonical actor ids.

use super::ActorRegistry;
use crate::{ActorId, RequestContext, RequestContextExt};

impl ActorRegistry {
    /// Resolve a flexible actor target string into a canonical [`ActorId`].
    ///
    /// Accepts three addressing formats used by WASM, HTTP, and gRPC callers:
    ///
    /// | Format | Example | Resolution |
    /// |--------|---------|------------|
    /// | Canonical | `alerts//channel::ns@node` | Parsed directly |
    /// | `actor_type:name` | `channel:alerts` | Live lookup then virtual |
    /// | Bare name / type | `channel` | Discover live actors by type |
    ///
    /// Resolution order (fastest to slowest):
    /// 1. Canonical `//` format → `ActorId::from_canonical` (zero registry traffic)
    /// 2. `type:name` → O(1) live lookup (type-index), then virtual definition build
    /// 3. Bare address → O(1) type-index lookup, then virtual definition build
    ///
    /// All three paths consult `VirtualActorManager` when no live actor is found so that
    /// passivated virtual actors can be addressed by short form.
    pub async fn resolve_actor_id(
        &self,
        ctx: &RequestContext,
        target: &str,
    ) -> Result<ActorId, String> {
        // Canonical format: fast path, no registry traffic.
        if target.contains("//") {
            return ActorId::from_canonical(target)
                .map_err(|e| format!("Invalid canonical actor ID '{target}': {e}"));
        }
        let namespace = ctx.namespace();
        match target.split_once(':') {
            Some((actor_type, name)) => {
                if actor_type.is_empty() || name.is_empty() {
                    return Err(format!(
                        "Invalid actor target format '{target}': type and name must both be non-empty"
                    ));
                }
                self.resolve_type_and_name(ctx, namespace, target, actor_type, name)
                    .await
            }
            None => self.resolve_bare_type(ctx, namespace, target).await,
        }
    }

    /// Resolves `actor_type:name`: a live actor of that type and name, then a virtual actor
    /// type or definition (which primes the instance), then a plain canonical build.
    async fn resolve_type_and_name(
        &self,
        ctx: &RequestContext,
        namespace: &str,
        target: &str,
        actor_type: &str,
        name: &str,
    ) -> Result<ActorId, String> {
        // The type index is keyed by the namespace of the ids, which is the context's.
        if let Some(live_id) = self.find_actor_of_type_by_name(ctx, actor_type, name).await {
            return Ok(live_id);
        }

        if let Some(manager) = self.virtual_manager() {
            // The left side may be a definition name rather than a type.
            let resolved_type = manager
                .resolve_actor_type_for_name(ctx, namespace, actor_type)
                .await;
            if let Some(type_meta) = manager
                .get_virtual_actor_type(ctx, namespace, &resolved_type)
                .await
            {
                let actor_id = ActorId::new(
                    name,
                    &resolved_type,
                    type_meta.namespace(),
                    &self.local_node_id,
                )
                .map_err(|e| format!("Cannot build actor ID for '{target}': {e}"))?;
                manager
                    .prime_instance_from_definition(ctx, &actor_id, &type_meta)
                    .await;
                return Ok(actor_id);
            }
            if let Some(def_meta) = manager
                .get_virtual_actor_definition(ctx, namespace, actor_type)
                .await
            {
                let def_ns = def_meta.namespace().to_string();
                let resolved = manager
                    .resolve_actor_type_for_name(ctx, &def_ns, actor_type)
                    .await;
                let actor_id = ActorId::new(name, &resolved, &def_ns, &self.local_node_id)
                    .map_err(|e| format!("Cannot build actor ID for '{target}': {e}"))?;
                manager
                    .prime_instance_from_definition(ctx, &actor_id, &def_meta)
                    .await;
                return Ok(actor_id);
            }
        }

        // Not virtual either: build the canonical id directly.
        ActorId::new(name, actor_type, namespace, &self.local_node_id)
            .map_err(|e| format!("Cannot build actor ID for '{target}': {e}"))
    }

    /// Resolves a bare address as an actor type: a live actor of that type (random pick for
    /// load balancing), then a registered virtual actor type used as a singleton.
    async fn resolve_bare_type(
        &self,
        ctx: &RequestContext,
        namespace: &str,
        target: &str,
    ) -> Result<ActorId, String> {
        if let Some(id) = self.pick_actor_of_type(ctx, target).await {
            return Ok(id);
        }

        if let Some(manager) = self.virtual_manager() {
            let resolved_type = manager
                .resolve_actor_type_for_name(ctx, namespace, target)
                .await;
            if let Some(type_meta) = manager
                .get_virtual_actor_type(ctx, namespace, &resolved_type)
                .await
            {
                // Singleton style: the resolved type is both name and type.
                let actor_id = ActorId::new(
                    &resolved_type,
                    &resolved_type,
                    type_meta.namespace(),
                    &self.local_node_id,
                )
                .map_err(|e| format!("Cannot build actor ID for '{target}': {e}"))?;
                manager
                    .prime_instance_from_definition(ctx, &actor_id, &type_meta)
                    .await;
                return Ok(actor_id);
            }
        }

        Err(format!(
            "No actor found for target '{}' in namespace '{}'",
            target, namespace
        ))
    }
}
