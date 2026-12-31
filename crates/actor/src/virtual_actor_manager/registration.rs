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

//! Registration of virtual actor instances, types and definitions, and metadata queries.

use std::collections::HashMap;
use std::sync::Arc;

use plexspaces_proto::actor::v1::ActorSpawnSpec;
use tokio::sync::RwLock;

use super::manager::VirtualActorManager;
use super::types::{InstanceKey, InstanceRecord, TypeKey, VirtualActorError, VirtualActorMetadata};
use crate::virtual_actor_lifecycle_facet::VirtualActorLifecycleFacet;
use crate::{ActorId, RequestContext, RequestContextExt};

/// Extracts the required actor type of a spawn spec.
fn required_actor_type(spec: &ActorSpawnSpec) -> Result<String, VirtualActorError> {
    let actor_type = spec
        .identity
        .as_ref()
        .map(|id| id.actor_type.clone())
        .unwrap_or_default();
    if actor_type.is_empty() {
        return Err(VirtualActorError::ActivationFailed(
            "actor_type is required (from proto Actor.actor_type)".to_string(),
        ));
    }
    Ok(actor_type)
}

impl VirtualActorManager {
    /// Registers a virtual actor instance (always addressable, may not be active) in the
    /// tenant of `ctx`.
    ///
    /// Fields the spec leaves empty are inherited from the instance's earlier registration and
    /// then from its type definition, both of the same tenant. A spec that names another tenant
    /// is refused; an empty one takes the caller's.
    pub async fn register(
        &self,
        ctx: &RequestContext,
        actor_id: ActorId,
        facet: Arc<RwLock<Box<dyn VirtualActorLifecycleFacet>>>,
        mut spec: ActorSpawnSpec,
    ) -> Result<(), VirtualActorError> {
        let actor_type = required_actor_type(&spec)?;
        if spec.tenant_id.is_empty() {
            spec.tenant_id = ctx.tenant_id().to_string();
        } else if spec.tenant_id != ctx.tenant_id() {
            return Err(VirtualActorError::ActivationFailed(format!(
                "Tenant isolation violation: caller tenant '{}' cannot register an actor in a different tenant",
                ctx.tenant_id()
            )));
        }

        let key = InstanceKey::new(ctx, &actor_id);
        let existing_instance_spec = {
            let instances = self.registry.instances.read().await;
            instances.get(&key).map(|record| record.spec(&actor_id))
        };
        let type_spec = {
            let types = self.registry.types.read().await;
            types
                .get(&TypeKey::new(
                    ctx.tenant_id(),
                    actor_id.namespace(),
                    &actor_type,
                ))
                .map(|m| m.spec.clone())
        };
        let merged_spec =
            merge_spec_with_registered(spec, existing_instance_spec.as_ref(), type_spec.as_ref());
        let idle_timeout = facet.read().await.get_lifecycle_state().await.idle_timeout;
        let idle_timeout_ms = u64::try_from(idle_timeout.as_millis()).unwrap_or(u64::MAX);
        self.registry
            .shortest_idle_timeout_ms
            .fetch_min(idle_timeout_ms, std::sync::atomic::Ordering::Relaxed);

        let record = InstanceRecord::new(
            merged_spec,
            &actor_id,
            Some(facet),
            &self.registry.spec_pool,
        );
        self.registry.instances.write().await.insert(key, record);
        Ok(())
    }

    /// Seeds per-instance metadata from a declaration-scoped definition.
    ///
    /// This keeps first activation aligned with the declaration the client addressed, even
    /// when several child specs share a behavior class. The spec is always refreshed from the
    /// definition (the ground truth) so the next activation re-derives its init payload from
    /// the definition's args, not stale instance args.
    pub async fn prime_instance_from_definition(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        definition: &VirtualActorMetadata,
    ) {
        let key = InstanceKey::new(ctx, actor_id);
        let mut instances = self.registry.instances.write().await;
        let facet = instances.get(&key).and_then(|record| record.facet.clone());
        let record = InstanceRecord::new(
            definition.spec.clone(),
            actor_id,
            facet,
            &self.registry.spec_pool,
        );
        instances.insert(key, record);
    }

    /// Returns whether `actor_id` is registered as a virtual actor in the tenant of `ctx`.
    ///
    /// True for a registered instance, for an actor type registered by type, and for an actor
    /// type registered through a named definition of the same namespace. This is about
    /// registration, not activity: virtual actors are always addressable. Another tenant's
    /// registrations never count.
    pub async fn is_virtual(&self, ctx: &RequestContext, actor_id: &ActorId) -> bool {
        if self
            .registry
            .instances
            .read()
            .await
            .contains_key(&InstanceKey::new(ctx, actor_id))
        {
            return true;
        }
        let type_key = TypeKey::of_actor(ctx, actor_id);
        if self.registry.types.read().await.contains_key(&type_key) {
            return true;
        }
        self.registry
            .named_actor_types
            .read()
            .await
            .contains(&type_key)
    }

    /// Returns the metadata governing `actor_id` for the tenant of `ctx`: its instance
    /// metadata, else the type-level definition of its actor type.
    ///
    /// The type-level fallback is the metadata an activation rebuilds from. Its tenant is the
    /// caller's by construction, which is what makes cross-tenant activation impossible.
    pub async fn resolve_metadata(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> Option<VirtualActorMetadata> {
        if let Some(metadata) = self.get_metadata(ctx, actor_id).await {
            return Some(metadata);
        }
        self.get_virtual_actor_type(ctx, actor_id.namespace(), actor_id.actor_type())
            .await
    }

    /// Registers a virtual actor definition for the tenant in `spec.tenant_id`.
    ///
    /// `spec` is the single source of truth for the actor's metadata. Callers include WASM
    /// applications (from `ChildSpec`), the Rust SDK and tests. A definition named differently
    /// from its actor type is stored per `(tenant, namespace, name)`; otherwise per
    /// `(tenant, namespace, actor_type)`.
    pub async fn register_virtual_actor_definition(
        &self,
        spec: ActorSpawnSpec,
    ) -> Result<(), VirtualActorError> {
        let actor_type = required_actor_type(&spec)?;
        // Activation re-spawns instances under the registered tenant, so a definition without
        // one could only ever be rebuilt as a tenantless actor.
        if spec.tenant_id.is_empty() {
            return Err(VirtualActorError::ActivationFailed(format!(
                "tenant_id is required to register virtual actor type '{actor_type}'"
            )));
        }
        let instance_name = spec
            .identity
            .as_ref()
            .map(|id| id.name.clone())
            .unwrap_or_default();
        let tenant_id = spec.tenant_id.clone();
        let namespace = spec.namespace.clone();
        let metadata = VirtualActorMetadata { spec, facet: None };

        if !instance_name.is_empty() && instance_name != actor_type {
            self.store_named_definition(
                &tenant_id,
                &namespace,
                &instance_name,
                &actor_type,
                metadata,
            )
            .await;
        } else {
            self.registry
                .types
                .write()
                .await
                .insert(TypeKey::new(&tenant_id, &namespace, &actor_type), metadata);
        }
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(actor_type = %actor_type, "Registered virtual actor definition");
        }
        Ok(())
    }

    /// Stores a definition under its declaration name and records that its type is virtual.
    async fn store_named_definition(
        &self,
        tenant_id: &str,
        namespace: &str,
        name: &str,
        actor_type: &str,
        metadata: VirtualActorMetadata,
    ) {
        let key = Self::definition_key(tenant_id, namespace, name);
        self.registry
            .name_to_actor_type
            .write()
            .await
            .insert(key.clone(), actor_type.to_string());
        self.registry
            .named_actor_types
            .write()
            .await
            .insert(TypeKey::new(tenant_id, namespace, actor_type));
        self.registry
            .named_definitions
            .write()
            .await
            .insert(key, metadata);
    }

    /// Returns the type-level definition of `actor_type` in the tenant of `ctx` and
    /// `namespace` (e.g. "inference_worker"), used for behavior lookup, facet recreation and
    /// canonical id construction.
    pub async fn get_virtual_actor_type(
        &self,
        ctx: &RequestContext,
        namespace: &str,
        actor_type: &str,
    ) -> Option<VirtualActorMetadata> {
        let key = TypeKey::new(ctx.tenant_id(), namespace, actor_type);
        self.registry.types.read().await.get(&key).cloned()
    }

    /// Returns the declaration-scoped definition registered under `name` in the tenant of
    /// `ctx` and `namespace`.
    pub async fn get_virtual_actor_definition(
        &self,
        ctx: &RequestContext,
        namespace: &str,
        name: &str,
    ) -> Option<VirtualActorMetadata> {
        let key = Self::definition_key(ctx.tenant_id(), namespace, name);
        self.registry
            .named_definitions
            .read()
            .await
            .get(&key)
            .cloned()
    }

    /// Resolves an instance name to its actor type (behavior class).
    ///
    /// HTTP routing receives the instance name (e.g. "inference_worker_a") but needs the
    /// behavior class (e.g. "inference_worker") to build the canonical id. Returns the name
    /// unchanged when it is not a named definition (name == type).
    pub async fn resolve_actor_type_for_name(
        &self,
        ctx: &RequestContext,
        namespace: &str,
        name: &str,
    ) -> String {
        let key = Self::definition_key(ctx.tenant_id(), namespace, name);
        self.registry
            .name_to_actor_type
            .read()
            .await
            .get(&key)
            .cloned()
            .unwrap_or_else(|| name.to_string())
    }

    /// Returns whether `actor_type` is registered as a type-level virtual actor in the tenant
    /// of `ctx` and `namespace`.
    pub async fn is_virtual_actor_type(
        &self,
        ctx: &RequestContext,
        namespace: &str,
        actor_type: &str,
    ) -> bool {
        let key = TypeKey::new(ctx.tenant_id(), namespace, actor_type);
        self.registry.types.read().await.contains_key(&key)
    }

    /// The shared copy of a virtual actor facet config of `actor_type` in the tenant of `ctx`
    /// and `namespace`, so the lifecycle facets of its instances hold one copy of it.
    pub fn share_facet_config(
        &self,
        ctx: &RequestContext,
        namespace: &str,
        actor_type: &str,
        config: serde_json::Value,
    ) -> Arc<serde_json::Value> {
        self.registry.facet_config_pool.intern(
            TypeKey::new(ctx.tenant_id(), namespace, actor_type),
            config,
        )
    }

    /// Returns the instance metadata of `actor_id` in the tenant of `ctx`; used to rebuild
    /// suspended actors.
    pub async fn get_metadata(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> Option<VirtualActorMetadata> {
        let instances = self.registry.instances.read().await;
        instances
            .get(&InstanceKey::new(ctx, actor_id))
            .map(|record| record.metadata(actor_id))
    }
}

/// Fills the fields of `spec` that were left empty from what is already registered.
///
/// `behavior_kind`, `facets` and `args` fall back first to the existing instance spec and then
/// to the type-level spec, so a re-registration (reactivation) never loses them.
pub(super) fn merge_spec_with_registered(
    spec: ActorSpawnSpec,
    existing_instance: Option<&ActorSpawnSpec>,
    type_level: Option<&ActorSpawnSpec>,
) -> ActorSpawnSpec {
    fn inherit<T: Clone>(
        provided: &T,
        is_empty: impl Fn(&T) -> bool,
        field: impl Fn(&ActorSpawnSpec) -> &T,
        existing_instance: Option<&ActorSpawnSpec>,
        type_level: Option<&ActorSpawnSpec>,
    ) -> T {
        if !is_empty(provided) {
            return provided.clone();
        }
        [existing_instance, type_level]
            .into_iter()
            .flatten()
            .map(&field)
            .find(|candidate| !is_empty(candidate))
            .cloned()
            .unwrap_or_else(|| provided.clone())
    }

    let behavior_kind = inherit(
        &spec.behavior_kind,
        |v: &String| v.is_empty(),
        |s| &s.behavior_kind,
        existing_instance,
        type_level,
    );
    let facets = inherit(
        &spec.facets,
        |v: &Vec<_>| v.is_empty(),
        |s| &s.facets,
        existing_instance,
        type_level,
    );
    let args = inherit(
        &spec.args,
        |v: &HashMap<String, String>| v.is_empty(),
        |s| &s.args,
        existing_instance,
        type_level,
    );
    ActorSpawnSpec {
        behavior_kind,
        facets,
        args,
        ..spec
    }
}
