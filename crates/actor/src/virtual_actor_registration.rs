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

//! One place to register virtual actor types, whatever the source (Rust SDK annotations,
//! `app-config.toml`, WASM applications).
//!
//! Every path ends in `VirtualActorManager::register_virtual_actor_definition` with an
//! `ActorSpawnSpec`, so activation later rebuilds the actor from the same data. Registering the
//! same type again replaces the earlier definition.

use plexspaces_facet::Facet;
use plexspaces_proto::actor::v1::ActorSpawnSpec;
use plexspaces_proto::common::v1::ActorIdentity;
use plexspaces_proto::common::v1::Facet as ProtoFacet;
use plexspaces_proto::v1::actor::ActorConfig;
use std::collections::HashMap;

/// Returns `proto_facets` if given, else converts the SDK facet objects to proto facets.
pub fn proto_facets_for_registration(
    facets: Option<&[Box<dyn Facet>]>,
    proto_facets: Option<&[ProtoFacet]>,
) -> Vec<ProtoFacet> {
    if let Some(proto_facets) = proto_facets {
        return proto_facets.to_vec();
    }

    facets
        .map(|facets| {
            facets
                .iter()
                .map(|facet| ProtoFacet {
                    r#type: facet.facet_type().to_string(),
                    config: value_to_proto_config(&facet.get_config()),
                    priority: facet.get_priority(),
                    state: HashMap::new(),
                    metadata: None,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn value_to_proto_config(value: &serde_json::Value) -> HashMap<String, String> {
    let mut config = HashMap::new();
    if let Some(obj) = value.as_object() {
        for (key, item) in obj {
            let encoded = match item {
                serde_json::Value::String(s) => s.clone(),
                _ => item.to_string(),
            };
            config.insert(key.clone(), encoded);
        }
    }
    config
}

/// Input of [`register_virtual_actor_type_consistent`].
#[derive(Default)]
pub struct VirtualActorTypeSpec<'a> {
    /// Behavior class; the key in both `VirtualActorManager` and the behavior registry.
    pub actor_type: String,
    /// Declaration-time name; empty for type-only registration.
    pub instance_name: String,
    /// Namespace the type is registered in.
    pub namespace: String,
    /// SDK facet objects (from Rust SDK annotations).
    pub facets: Option<&'a [Box<dyn plexspaces_facet::Facet>]>,
    /// Proto facets (from WASM `app-config.toml`); win over `facets`.
    pub proto_facets: Option<&'a [ProtoFacet]>,
    /// Actor runtime configuration.
    pub actor_config: Option<ActorConfig>,
    /// Tenant the virtual actor type belongs to; required, because activation re-spawns
    /// instances under it.
    pub tenant_id: String,
    /// Init arguments handed to the actor at activation (`ActorSpawnSpec.args`).
    pub args: HashMap<String, String>,
}

/// Builds an `ActorSpawnSpec` from `spec` and registers it via [`register_virtual_actor_definition`].
pub async fn register_virtual_actor_type_consistent(
    manager: &crate::VirtualActorManager,
    spec: VirtualActorTypeSpec<'_>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let VirtualActorTypeSpec {
        actor_type,
        instance_name,
        namespace,
        facets,
        proto_facets,
        actor_config,
        tenant_id,
        args,
    } = spec;
    let effective_proto_facets = proto_facets_for_registration(facets, proto_facets);
    // behavior_kind is unknown here; callers that know it use register_virtual_actor_definition.
    let spawn_spec = ActorSpawnSpec {
        identity: Some(ActorIdentity {
            name: instance_name,
            actor_type,
        }),
        role: String::new(),
        namespace,
        tenant_id,
        behavior_kind: String::new(),
        args,
        facets: effective_proto_facets,
        labels: HashMap::new(),
        config: actor_config,
        visibility: 0,
        ..Default::default()
    };
    register_virtual_actor_definition(manager, spawn_spec).await
}

/// Stores `spec` in the manager so activation can later derive the init bytes from it.
///
/// Failure is logged and returned; the actor still works if spawned directly, but
/// auto-activation will fail.
pub async fn register_virtual_actor_definition(
    manager: &crate::VirtualActorManager,
    spec: ActorSpawnSpec,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let actor_type = spec
        .identity
        .as_ref()
        .map(|id| id.actor_type.clone())
        .unwrap_or_default();
    let namespace = spec.namespace.clone();

    manager
        .register_virtual_actor_definition(spec)
        .await
        .map_err(|e| {
            tracing::warn!(
                actor_type = %actor_type,
                namespace = %namespace,
                error = %e,
                "Failed to register virtual actor type (actor will still work, but auto-activation may fail)"
            );
            Box::new(std::io::Error::other(e.to_string()))
                as Box<dyn std::error::Error + Send + Sync>
        })?;

    if tracing::enabled!(tracing::Level::TRACE) {
        tracing::trace!(
            actor_type = %actor_type,
            namespace = %namespace,
            "Registered virtual actor type for auto-activation"
        );
    }

    Ok(())
}
