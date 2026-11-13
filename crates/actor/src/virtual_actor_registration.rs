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

//! Centralized virtual actor type registration helper
//!
//! ## Purpose
//! Provides helper functions to register virtual actor types from SDK annotations,
//! app-config.toml, or WASM applications. Ensures consistent behavior across all
//! languages and entry points using `ActorSpawnSpec` as the single source of truth.
//!
//! ## Design
//! - `register_virtual_actor_definition` takes `ActorSpawnSpec` directly — no intermediate struct.
//! - `register_virtual_actor_type_consistent` is a convenience wrapper for callers that build
//!   registration data from SDK facets + proto facets rather than a fully-formed spec.
//! - Idempotent (safe to call multiple times).

use plexspaces_facet::Facet;
use plexspaces_proto::actor::v1::ActorSpawnSpec;
use plexspaces_proto::common::v1::ActorIdentity;
use plexspaces_proto::common::v1::Facet as ProtoFacet;
use plexspaces_proto::v1::actor::ActorConfig;
use std::collections::HashMap;

/// Convert SDK/runtime facets into proto-shaped facets for shared metadata.
///
/// Prefers proto_facets when provided; otherwise converts SDK trait objects.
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

/// Parameters for [`register_virtual_actor_type_consistent`].
#[derive(Default)]
pub struct VirtualActorTypeSpec<'a> {
    /// Behavior class (VirtualActorManager key, BehaviorRegistry key).
    pub actor_type: String,
    /// Declaration-time name; empty for type-only registration.
    pub instance_name: String,
    /// Namespace for isolation.
    pub namespace: String,
    /// Optional SDK trait-object facets (from Rust SDK annotations).
    pub facets: Option<&'a [Box<dyn plexspaces_facet::Facet>]>,
    /// Optional proto facets (from WASM app-config.toml).
    pub proto_facets: Option<&'a [ProtoFacet]>,
    /// Optional actor runtime configuration.
    pub actor_config: Option<ActorConfig>,
    /// Tenant the virtual actor type belongs to; required, because activation re-spawns
    /// instances under it.
    pub tenant_id: String,
    /// Init arguments handed to the actor at activation (`ActorSpawnSpec.args`).
    pub args: HashMap<String, String>,
}

/// Register a virtual actor type consistently across all entry points.
///
/// Convenience wrapper that constructs an `ActorSpawnSpec` from [`VirtualActorTypeSpec`]
/// and delegates to `register_virtual_actor_definition`.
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
    // behavior_kind is not known at this call site — callers that know it should call
    // register_virtual_actor_definition directly with a fully-formed ActorSpawnSpec.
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

/// Register a virtual actor definition using `ActorSpawnSpec` as the single source of truth.
///
/// ## Purpose
/// All registration paths (WASM `ChildSpec`, Rust SDK `spawn_with_facets`, tests) converge here.
/// Stores the spec in `VirtualActorManager` so `wasm_init_payload` can derive init bytes at
/// activation time without any intermediate JSON encoding.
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
