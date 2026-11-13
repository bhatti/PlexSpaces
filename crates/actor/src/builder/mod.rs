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

//! # Actor Builder
//!
//! ## Purpose
//! Provides a fluent, builder-style API for creating actors with sensible defaults.
//! This is part of Option C: Unified Actor Design - making the framework feel like ONE.
//!
//! ## Design Principles
//! - **Simplicity**: Sensible defaults, minimal required configuration
//! - **Extensibility**: Add facets and capabilities via builder methods
//! - **Consistency**: One way to create actors, regardless of type
//!
//! ## Examples
//!
//! ### Simple Actor Creation
//! ```rust,ignore
//! use plexspaces_actor::ActorBuilder;
//! use crate::Actor;
//!
//! struct MyBehavior;
//! impl Actor for MyBehavior { /* ... */ }
//!
//! let actor = ActorBuilder::new(MyBehavior::new())
//!     .with_name("my-actor")
//     .build(service_locator, node_id)
//     .await?;
//! ```
//!
//! ### Actor with Facets
//! `build()` and `spawn()` attach the declared facets once the actor carries its final id and
//! context.
//! ```rust,ignore
//! let actor_ref = ActorBuilder::new(MyBehavior::new())
//!     .with_name("durable-counter")
//!     .with_facet(Facet::durability(DurabilityConfig::default()))
//!     .with_facet(Facet::virtual_actor(VirtualActorConfig::default()))
//!     .spawn(&ctx, service_locator)
//!     .await?;
//! ```

use crate::Actor;
use plexspaces_proto::actor::v1::{ActorSpawnSpec, ActorVisibility};
use plexspaces_proto::v1::actor::ActorConfig;
use std::collections::HashMap;

/// Builder for creating actors with a fluent API
///
/// ## Purpose
/// Simplifies actor creation by providing sensible defaults and a fluent interface.
/// This is the unified way to create actors in PlexSpaces.
///
/// ## Design
/// - Uses builder pattern for configuration
/// - Uses [`ActorSpawnSpec`] as the configuration source of truth
/// - Supports facet-based extensibility
/// - Single entry point for all actor types
pub struct ActorBuilder {
    behavior: Box<dyn Actor>,
    spawn_spec: ActorSpawnSpec,
    facets: Vec<Box<dyn plexspaces_facet::Facet>>,
}

impl ActorBuilder {
    /// Create a new actor builder with the given behavior
    ///
    /// ## Arguments
    /// * `behavior` - The actor behavior implementation
    ///
    /// ## Example
    /// ```rust,ignore
    /// let builder = ActorBuilder::new(MyBehavior::new());
    /// ```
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

    /// Create an actor builder pre-populated from an [`ActorSpawnSpec`].
    ///
    /// ## Purpose
    /// Primary entry point when the caller already has an `ActorSpawnSpec` (e.g. from
    /// `VirtualActorMetadata.spec` during reactivation). The returned builder is configured
    /// with identity, namespace, tenant_id, config, and labels from the spec; the caller can
    /// further override via the existing `with_*` setters.
    ///
    /// ## Example
    /// ```rust,ignore
    /// let builder = ActorBuilder::from_spec(Box::new(MyBehavior), spec);
    /// let actor = builder.build(service_locator, node_id).await?;
    /// ```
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

    /// Snapshot builder fields into an [`ActorSpawnSpec`] for factory / RPC boundaries.
    ///
    /// `runtime_actor_type` must be the resolved behavior class (for example after virtual-name
    /// resolution), matching [`ActorFactory`] expectations.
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

    /// Consume the builder into `(spec, behavior, runtime_facets)` without creating a mailbox.
    ///
    /// Use with [`ActorFactory::spawn_actor`](crate::ActorFactory::spawn_actor) when the
    /// behavior is created from [`crate::BehaviorRegistry`], or with
    /// [`ActorFactoryImpl::spawn_built_actor_impl`](crate::ActorFactoryImpl::spawn_built_actor_impl)
    /// when the caller already holds a concrete [`Actor`](crate::Actor). Proto facets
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

    /// Set the actor name used by runtime-owned ActorId construction.
    ///
    /// ## Arguments
    /// * `name` - Stable actor name component
    ///
    /// ## Example
    /// ```rust,ignore
    /// let builder = ActorBuilder::new(MyBehavior::new())
    ///     .with_name("counter-actor");
    /// ```
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        let mut identity = self.spawn_spec.identity.take().unwrap_or_default();
        identity.name = name.into();
        self.spawn_spec.identity = Some(identity);
        self
    }

    /// Set the namespace for this actor
    ///
    /// ## Arguments
    /// * `namespace` - Namespace string (default: "default")
    ///
    /// ## Example
    /// ```rust,ignore
    /// let builder = ActorBuilder::new(MyBehavior::new())
    ///     .with_namespace("production");
    /// ```
    pub fn with_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.spawn_spec.namespace = namespace.into();
        self
    }

    /// Set tenant ID for multi-tenancy
    ///
    /// ## Arguments
    /// * `tenant_id` - Tenant identifier (empty string if auth disabled)
    ///
    /// ## Example
    /// ```rust,ignore
    /// let builder = ActorBuilder::new(MyBehavior::new())
    ///     .with_tenant_id("tenant-123");
    /// ```
    pub fn with_tenant_id(mut self, tenant_id: impl Into<String>) -> Self {
        self.spawn_spec.tenant_id = tenant_id.into();
        self
    }

    /// Enable durability facet for this actor (convenience method)
    ///
    /// ## Purpose
    /// Adds durability/journaling capability to the actor. The facet will be attached
    /// after the actor is built using in-memory storage by default.
    ///
    /// ## Note
    /// This is a convenience method. For production use with persistent storage,
    /// attach the facet manually after building the actor.
    ///
    /// ## Example
    /// ```rust,ignore
    /// let actor = ActorBuilder::new(MyBehavior::new())
    ///     .with_name("durable-counter")
    ///     .with_durability()
    ///     .build(service_locator, node_id)
    ///     .await?;
    /// ```
    pub fn with_durability(mut self) -> Self {
        // Store durability config in actor config properties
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

    /// Attach a facet to this actor
    ///
    /// ## Purpose
    /// Adds a facet (e.g., DurabilityFacet, VirtualActorFacet) to the actor.
    /// Facets are attached by `build()` and `spawn()`, once the actor carries its final id and
    /// context.
    ///
    /// ## Arguments
    /// * `facet` - The facet to attach (e.g., DurabilityFacet, VirtualActorFacet)
    ///
    /// ## Example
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
    /// let actor_ref = ActorBuilder::new(MyBehavior::new())
    ///     .with_name("my-actor")
    ///     .with_facet(durability_facet)
    ///     .spawn(&ctx, service_locator)
    ///     .await?;
    /// ```
    pub fn with_facet(mut self, facet: Box<dyn plexspaces_facet::Facet>) -> Self {
        self.facets.push(facet);
        self
    }

    /// Enable virtual actor facet for this actor (convenience method)
    ///
    /// ## Purpose
    /// Makes the actor a virtual actor (Orleans-style) with automatic
    /// activation/deactivation based on idle timeout.
    ///
    /// ## Example
    /// ```rust,ignore
    /// let actor = ActorBuilder::new(MyBehavior::new())
    ///     .with_name("user-actor")
    ///     .with_virtual_actor()
    ///     .build(service_locator, node_id)
    ///     .await?;
    /// ```
    pub fn with_virtual_actor(mut self) -> Self {
        // Store virtual actor config in actor config properties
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

    /// Set the actor configuration (from proto)
    ///
    /// ## Arguments
    /// * `config` - Actor configuration (resource requirements, shard groups, etc.)
    ///
    /// ## Example
    /// ```rust,ignore
    /// let mut actor_config = ActorConfig::default();
    /// actor_config.resource_requirements = Some(resource_requirements);
    /// let builder = ActorBuilder::new(MyBehavior::new())
    ///     .with_config(Some(actor_config));
    /// ```
    pub fn with_config(mut self, config: Option<ActorConfig>) -> Self {
        self.spawn_spec.config = config;
        self
    }

    /// Set resource requirements (convenience method)
    ///
    /// ## Arguments
    /// * `cpu_cores` - CPU cores (converted to CPU percent, assuming 100% per core)
    /// * `memory_bytes` - Memory in bytes
    /// * `disk_bytes` - Disk space in bytes (stored in config properties)
    /// * `gpu_count` - GPU count (stored in config properties)
    /// * `labels` - Labels map (stored in config properties)
    /// * `actor_groups` - Shard groups list (stored in config properties)
    ///
    /// ## Example
    /// ```rust,ignore
    /// let actor_ref = ActorBuilder::new(Box::new(MyBehavior))
    ///     .with_resource_requirements(
    ///         2.0,  // 2 CPU cores
    ///         1024 * 1024 * 1024,  // 1GB memory
    ///         0,  // No disk
    ///         0,  // No GPU
    ///         HashMap::new(),
    ///         vec![],
    ///     )
    ///     .spawn(service_locator)
    ///     .await?;
    /// ```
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
        // Convert CPU cores to CPU percent (assuming 100% per core)
        let max_cpu_percent = (cpu_cores * 100.0) as f32;

        // Create ResourceContract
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

        // Get or create ActorConfig
        let mut config = self.spawn_spec.config.take().unwrap_or_default();

        // Set resource contract in config (if ActorConfig has this field)
        // For now, store in properties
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

    /// Configure actor to use a WASM module for implementation
    ///
    /// ## Purpose
    /// Enables polyglot actors by specifying a WASM module that implements
    /// the actor behavior. The module must be deployed to the cluster first.
    ///
    /// ## Arguments
    /// * `module_name` - Name of the WASM module (e.g., "counter-actor")
    /// * `module_version` - Module version (semantic versioning, e.g., "1.0.0")
    /// * `module_hash` - SHA-256 hash of the module for cache lookup
    ///
    /// ## Design Notes
    /// - WASM module info is stored in ActorConfig metadata/labels
    /// - Module must be deployed via WasmRuntimeService before actor creation
    /// - Module is content-addressed by hash for efficient caching
    ///
    /// ## Example
    /// ```rust,ignore
    /// let builder = ActorBuilder::new(MyBehavior::new())
    ///     .with_name("wasm-counter")
    ///     .with_wasm_module("counter-actor", "1.0.0", "abc123...");
    /// ```
    pub fn with_wasm_module(
        mut self,
        module_name: impl Into<String>,
        module_version: impl Into<String>,
        module_hash: impl Into<String>,
    ) -> Self {
        // Get or create ActorConfig
        let mut config = self.spawn_spec.config.take().unwrap_or_default();

        // Store WASM module info in properties map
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
