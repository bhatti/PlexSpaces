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

//! `ActorBuilder`: a fluent way to describe one actor (name, namespace, facets, config) and
//! then `build()` it or `spawn()` it.
//!
//! The builder keeps an `ActorSpawnSpec` (the proto description of an actor, the same one the
//! factory and gRPC use) plus Rust-only facet objects. `build` makes an unstarted actor;
//! `spawn` also starts it on this node and registers it in the `ActorRegistry`.
//!
//! Invariant: facets are attached only after the actor has its final id, tenant and namespace,
//! because a facet reads them when it is attached.
//!
//! Most application code should use the SDK `spawn*` helpers instead of this builder.
//!
//! ```rust,ignore
//! let actor_ref = ActorBuilder::new(Box::new(MyBehavior::new()))
//!     .with_name("durable-counter")
//!     .with_facet(durability_facet)
//!     .spawn(&ctx, service_locator)
//!     .await?;
//! ```

use crate::Actor;
use plexspaces_proto::actor::v1::{ActorSpawnSpec, ActorVisibility};
use plexspaces_proto::v1::actor::ActorConfig;
use std::collections::HashMap;

/// Fluent builder for one actor. The [`ActorSpawnSpec`] is the single source of truth for its
/// configuration; facets are kept separately because they are Rust objects, not proto data.
pub struct ActorBuilder {
    behavior: Box<dyn Actor>,
    spawn_spec: ActorSpawnSpec,
    facets: Vec<Box<dyn plexspaces_facet::Facet>>,
}

impl ActorBuilder {
    /// Starts a builder around `behavior`, with public visibility and no name yet (a ULID is
    /// generated at build time).
    pub fn new(behavior: Box<dyn Actor>) -> Self {
        Self {
            behavior,
            spawn_spec: ActorSpawnSpec {
                identity: None,
                role: String::new(),
                namespace: String::new(),
                tenant_id: String::new(),
                visibility: ActorVisibility::ActorVisibilityPublic as i32,
                behavior_kind: String::new(),
                args: HashMap::new(),
                facets: vec![],
                labels: HashMap::new(),
                config: None,
                ..Default::default()
            },
            facets: Vec::new(),
        }
    }

    /// Starts a builder from an existing [`ActorSpawnSpec`] (for example the spec stored for a
    /// virtual actor). The `with_*` setters can still override its fields.
    pub fn from_spec(
        behavior: Box<dyn Actor>,
        spec: &plexspaces_proto::actor::v1::ActorSpawnSpec,
    ) -> Self {
        Self {
            behavior,
            spawn_spec: spec.clone(),
            facets: Vec::new(),
        }
    }

    /// Copies the builder's spec for a factory or RPC call. `runtime_actor_type` must be the
    /// resolved behavior class (for example after virtual-name resolution); an empty string
    /// keeps the spec's own type.
    pub fn to_spawn_spec(&self, runtime_actor_type: impl Into<String>) -> ActorSpawnSpec {
        let mut spec = self.spawn_spec.clone();
        let actor_type = runtime_actor_type.into();
        let mut identity = spec.identity.take().unwrap_or_default();
        if !actor_type.is_empty() {
            identity.actor_type = actor_type;
        }
        spec.identity = Some(identity);
        spec
    }

    /// Splits the builder into `(spec, behavior, runtime_facets)` without creating a mailbox.
    ///
    /// Use with [`ActorFactory::spawn_actor`](crate::ActorFactory::spawn_actor) when the
    /// behavior is created from [`crate::BehaviorRegistry`], or with
    /// [`ActorFactoryImpl::spawn_built_actor_impl`](crate::ActorFactoryImpl::spawn_built_actor_impl)
    /// when the caller already holds a concrete [`Actor`]. Proto facets
    /// belong on [`ActorSpawnSpec::facets`](plexspaces_proto::actor::v1::ActorSpawnSpec::facets);
    /// this type’s `facets` vector is Rust-only instantiated facets.
    pub fn into_spawn_inputs(
        self,
        runtime_actor_type: impl Into<String>,
    ) -> (
        ActorSpawnSpec,
        Box<dyn Actor>,
        Vec<Box<dyn plexspaces_facet::Facet>>,
    ) {
        let spec = self.to_spawn_spec(runtime_actor_type);
        let behavior = self.behavior;
        let facets = self.facets;
        (spec, behavior, facets)
    }

    /// Sets the name part of the actor id. Keep it stable: the same name addresses the same
    /// actor.
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        let mut identity = self.spawn_spec.identity.take().unwrap_or_default();
        identity.name = name.into();
        self.spawn_spec.identity = Some(identity);
        self
    }

    /// Sets the namespace (grouping inside a tenant). `build` uses `"default"` if unset;
    /// `spawn` overwrites it with the namespace of its `ctx`.
    pub fn with_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.spawn_spec.namespace = namespace.into();
        self
    }

    /// Sets the tenant (isolation boundary). `spawn` overwrites it with the tenant of its `ctx`.
    pub fn with_tenant_id(mut self, tenant_id: impl Into<String>) -> Self {
        self.spawn_spec.tenant_id = tenant_id.into();
        self
    }

    /// Records `facet.durability.enabled = true` in the actor config properties.
    ///
    /// This only sets a flag. No code under `crates/` reads it and it attaches no facet, so to
    /// get durability pass a `DurabilityFacet` to [`Self::with_facet`].
    pub fn with_durability(mut self) -> Self {
        let mut config = self.spawn_spec.config.take().unwrap_or_default();
        config.properties.insert(
            "facet.durability.enabled".to_string(),
            prost_types::Any {
                type_url: "type.googleapis.com/google.protobuf.BoolValue".to_string(),
                value: vec![1], // true
            },
        );
        self.spawn_spec.config = Some(config);
        self
    }

    /// Adds a facet (a pluggable capability such as durability or a timer). It is attached by
    /// `build()` and `spawn()`, once the actor has its final id and context.
    ///
    /// # Examples
    /// ```rust,ignore
    /// use plexspaces_journaling::{DurabilityFacet, SqliteJournalStorage};
    ///
    /// let storage = std::sync::Arc::new(SqliteJournalStorage::new(":memory:").await?);
    /// let durability_facet = Box::new(DurabilityFacet::new(
    ///     storage,
    ///     serde_json::json!({}),
    ///     50,
    /// ));
    ///
    /// let actor_ref = ActorBuilder::new(Box::new(MyBehavior::new()))
    ///     .with_name("my-actor")
    ///     .with_facet(durability_facet)
    ///     .spawn(&ctx, service_locator)
    ///     .await?;
    /// ```
    pub fn with_facet(mut self, facet: Box<dyn plexspaces_facet::Facet>) -> Self {
        self.facets.push(facet);
        self
    }

    /// Records `facet.virtual_actor.enabled = true` in the actor config properties.
    ///
    /// Like [`Self::with_durability`], this only sets a flag that nothing under `crates/` reads.
    /// To make the actor virtual (activated on demand, passivated when idle), pass a
    /// virtual actor facet to [`Self::with_facet`].
    pub fn with_virtual_actor(mut self) -> Self {
        let mut config = self.spawn_spec.config.take().unwrap_or_default();
        config.properties.insert(
            "facet.virtual_actor.enabled".to_string(),
            prost_types::Any {
                type_url: "type.googleapis.com/google.protobuf.BoolValue".to_string(),
                value: vec![1], // true
            },
        );
        self.spawn_spec.config = Some(config);
        self
    }

    /// Replaces the proto [`ActorConfig`] (mailbox size, resources, shard groups, ...).
    pub fn with_config(mut self, config: Option<ActorConfig>) -> Self {
        self.spawn_spec.config = config;
        self
    }

    /// Records CPU and memory limits in the config properties, adds `labels` to the spec, and
    /// sets the actor groups (shard groups) of the config.
    ///
    /// `cpu_cores` becomes a percent (100 per core). `_disk_bytes` and `_gpu_count` are accepted
    /// but ignored today.
    pub fn with_resource_requirements(
        mut self,
        cpu_cores: f64,
        memory_bytes: usize,
        _disk_bytes: usize,
        _gpu_count: i32,
        labels: std::collections::HashMap<String, String>,
        actor_groups: Vec<String>,
    ) -> Self {
        use crate::resource::ResourceContract;
        let max_cpu_percent = (cpu_cores * 100.0) as f32;

        let _resource_contract = ResourceContract {
            max_cpu_percent,
            max_memory_bytes: memory_bytes as u64,
            max_io_ops_per_sec: None,
            guaranteed_bandwidth_mbps: None,
            max_execution_time: Some(prost_types::Duration {
                seconds: 300,
                nanos: 0,
            }),
        };

        let mut config = self.spawn_spec.config.take().unwrap_or_default();

        use prost_types::Any;
        config.properties.insert(
            "resource.max_cpu_percent".to_string(),
            Any {
                type_url: "type.googleapis.com/google.protobuf.FloatValue".to_string(),
                value: max_cpu_percent.to_le_bytes().to_vec(),
            },
        );
        config.properties.insert(
            "resource.max_memory_bytes".to_string(),
            Any {
                type_url: "type.googleapis.com/google.protobuf.UInt64Value".to_string(),
                value: (memory_bytes as u64).to_le_bytes().to_vec(),
            },
        );

        self.spawn_spec.labels.extend(labels);
        config.actor_groups = actor_groups;

        self.spawn_spec.config = Some(config);

        self
    }

    /// Records the WASM module name, version and SHA-256 hash in the config properties
    /// (`wasm.module.*`).
    ///
    /// The module must already be deployed. No code under `crates/` reads these keys; the
    /// factory finds WASM behaviors through the behavior registry instead.
    pub fn with_wasm_module(
        mut self,
        module_name: impl Into<String>,
        module_version: impl Into<String>,
        module_hash: impl Into<String>,
    ) -> Self {
        let mut config = self.spawn_spec.config.take().unwrap_or_default();

        use prost_types::Any;

        config.properties.insert(
            "wasm.module.name".to_string(),
            Any {
                type_url: "type.googleapis.com/google.protobuf.StringValue".to_string(),
                value: module_name.into().into_bytes(),
            },
        );
        config.properties.insert(
            "wasm.module.version".to_string(),
            Any {
                type_url: "type.googleapis.com/google.protobuf.StringValue".to_string(),
                value: module_version.into().into_bytes(),
            },
        );
        config.properties.insert(
            "wasm.module.hash".to_string(),
            Any {
                type_url: "type.googleapis.com/google.protobuf.StringValue".to_string(),
                value: module_hash.into().into_bytes(),
            },
        );

        self.spawn_spec.config = Some(config);
        self
    }
}

mod build;
mod spawn;

#[cfg(test)]
mod tests;
