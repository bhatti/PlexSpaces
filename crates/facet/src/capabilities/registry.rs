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

//! Object Registry Capability Facet
//!
//! ## Purpose
//! Provides service discovery capabilities to actors as a runtime-attachable facet.
//! This follows the same pattern as KeyValueFacet and LockFacet - actors send messages
//! with specific message types, and the facet intercepts and handles them using the
//! real ObjectRegistry backend.
//!
//! ## Design Pattern
//! - **Message Interception**: Facet intercepts messages with types like `"register_object"`, `"lookup_object"`, etc.
//! - **Short-Circuit Handling**: Facet handles the operation and returns result without calling the actor
//! - **Works for Rust and WASM**: Both Rust and WASM actors send messages, facet handles them uniformly
//! - **Uses Real Backend**: Wraps the node's ObjectRegistry (based on node config)
//!
//! ## Message Types
//! - `"register_object"`: Register an object in the registry
//! - `"unregister_object"`: Unregister an object
//! - `"lookup_object"`: Lookup an object by ID
//! - `"discover_objects"`: Discover objects with filters (`offset`, then `limit`, same as ObjectRegistry)
//!
//! ## Tenant scope
//! Operations run under the tenant and namespace of the actor the facet is attached to
//! (`_tenant_id` / `_namespace` in the `on_attach` config). Attaching without a non-empty
//! `_tenant_id` (or without `_namespace`) is rejected.
//!
//! ## Metrics
//! `plexspaces_facet_registry_operations_total{operation, outcome, tenant_id, namespace}`
//! where `operation` is one of the four message types above and `outcome` is `ok` or `error`.

use async_trait::async_trait;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;

use crate::{Facet, FacetError, InterceptResult};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::object_registry::v1::{HealthStatus, ObjectRegistration};
use tracing::{debug, error, instrument};

/// Default priority for RegistryFacet
pub const REGISTRY_FACET_DEFAULT_PRIORITY: i32 = 30;

/// Configuration for registry facet
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RegistryConfig {
    /// Default object type if not specified
    pub default_object_type: Option<String>,
}

impl Default for RegistryConfig {
    fn default() -> Self {
        RegistryConfig {
            default_object_type: Some("Actor".to_string()),
        }
    }
}

/// Trait for object registry implementations (to avoid circular dependency with plexspaces-actor)
#[allow(clippy::too_many_arguments)]
#[async_trait]
pub trait RegistryBackend: Send + Sync {
    /// Register an object
    async fn register(
        &self,
        ctx: &RequestContext,
        registration: ObjectRegistration,
    ) -> Result<(), String>;

    /// Unregister an object
    async fn unregister(
        &self,
        ctx: &RequestContext,
        object_id: &str,
        object_type: Option<String>,
    ) -> Result<(), String>;

    /// Lookup an object by ID
    async fn lookup(
        &self,
        ctx: &RequestContext,
        object_id: &str,
        object_type: Option<String>,
    ) -> Result<Option<ObjectRegistration>, String>;

    /// Discover objects with filters.
    ///
    /// Pagination matches `plexspaces_actor::ObjectRegistry::discover`: **`offset` first, then `limit`**.
    async fn discover(
        &self,
        ctx: &RequestContext,
        object_type: Option<String>,
        name: Option<String>,
        labels: Option<Vec<String>>,
        health_status: Option<String>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<ObjectRegistration>, String>;
}

/// Registry operations handled by the facet; also the bounded `operation` metric label.
#[derive(Clone, Copy, Debug)]
enum Operation {
    Register,
    Unregister,
    Lookup,
    Discover,
}

impl Operation {
    fn from_method(method: &str) -> Option<Self> {
        match method {
            "register_object" => Some(Operation::Register),
            "unregister_object" => Some(Operation::Unregister),
            "lookup_object" => Some(Operation::Lookup),
            "discover_objects" => Some(Operation::Discover),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Operation::Register => "register_object",
            Operation::Unregister => "unregister_object",
            Operation::Lookup => "lookup_object",
            Operation::Discover => "discover_objects",
        }
    }
}

#[derive(Deserialize)]
struct RegisterArgs {
    object_id: String,
    object_type: Option<String>,
    object_category: Option<String>,
    grpc_address: String,
    metadata: Option<HashMap<String, String>>,
    capabilities: Option<Vec<String>>,
    labels: Option<Vec<String>>,
    health_status: Option<String>,
}

#[derive(Deserialize)]
struct ObjectKeyArgs {
    object_id: String,
    object_type: Option<String>,
}

#[derive(Deserialize)]
struct DiscoverArgs {
    object_type: Option<String>,
    name: Option<String>,
    labels: Option<Vec<String>>,
    health_status: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
}

/// Default page size for `discover_objects`
const DEFAULT_DISCOVER_LIMIT: usize = 100;

fn parse_health_status(status: &str) -> HealthStatus {
    match status {
        "Healthy" | "healthy" => HealthStatus::HealthStatusHealthy,
        "Unhealthy" | "unhealthy" | "Dead" | "dead" => HealthStatus::HealthStatusDead,
        _ => HealthStatus::HealthStatusUnknown,
    }
}

/// Object registry capability facet
///
/// ## Purpose
/// Provides service discovery to actors via message interception.
/// Actors send messages with registry operation types, facet handles them using ObjectRegistry.
pub struct RegistryFacet {
    /// Facet configuration as Value (immutable, for Facet trait)
    config_value: Value,
    /// Facet priority (immutable)
    priority: i32,
    /// Object registry implementation
    object_registry: Arc<dyn RegistryBackend>,
    /// Configuration (parsed from config_value)
    config: RegistryConfig,
    /// Whether the node authenticates requests: request validation only requires a tenant then
    auth_enabled: bool,
    /// Tenant ID of the actor this facet is attached to (empty if not set)
    tenant_id: String,
    /// Namespace of the actor this facet is attached to (empty if not set)
    namespace: String,
}

impl RegistryFacet {
    /// Create a new registry facet
    ///
    /// ## Arguments
    /// * `object_registry` - Object registry backend (implements RegistryBackend trait)
    /// * `config` - Facet configuration JSON
    /// * `priority` - Facet priority
    /// * `auth_enabled` - Whether the node authenticates requests; the facet's request context
    ///   then requires a tenant
    pub fn new(
        object_registry: Arc<dyn RegistryBackend>,
        config: Value,
        priority: i32,
        auth_enabled: bool,
    ) -> Self {
        let registry_config = serde_json::from_value::<RegistryConfig>(config.clone())
            .unwrap_or_else(|_| RegistryConfig::default());

        RegistryFacet {
            config_value: config,
            priority,
            object_registry,
            config: registry_config,
            auth_enabled,
            tenant_id: String::new(),
            namespace: String::new(),
        }
    }

    fn parse<T: DeserializeOwned>(args: &[u8]) -> Result<T, FacetError> {
        serde_json::from_slice(args).map_err(|e| FacetError::InvalidConfig(e.to_string()))
    }

    fn encode(value: &Value) -> Result<Vec<u8>, FacetError> {
        serde_json::to_vec(value).map_err(|e| FacetError::InterceptionFailed(e.to_string()))
    }

    fn backend_error(e: String) -> FacetError {
        FacetError::InterceptionFailed(e)
    }

    /// Builds the request context from the attached tenant/namespace; request validation only
    /// requires a tenant when the node has authentication enabled.
    fn request_context(&self) -> Result<RequestContext, FacetError> {
        let auth_enabled = self.auth_enabled;
        RequestContext::new(self.tenant_id.clone(), self.namespace.clone(), auth_enabled).map_err(
            |e| {
                error!(tenant_id = %self.tenant_id, namespace = %self.namespace, auth_enabled, error = %e, "RegistryFacet: failed to create RequestContext");
                FacetError::InvalidConfig(format!("Failed to create RequestContext: {}", e))
            },
        )
    }

    fn registration_from(
        &self,
        ctx: &RequestContext,
        args: RegisterArgs,
    ) -> Result<ObjectRegistration, FacetError> {
        let object_type = args
            .object_type
            .or_else(|| self.config.default_object_type.clone())
            .unwrap_or_else(|| "Actor".to_string());
        let object_type = plexspaces_common::parse_object_type(&object_type)
            .map_err(FacetError::InvalidConfig)?;
        let health_status = args
            .health_status
            .as_deref()
            .map(parse_health_status)
            .map_or(0, |s| s as i32);
        let metadata = args
            .metadata
            .map(|labels| plexspaces_proto::common::v1::Metadata {
                labels,
                ..Default::default()
            });

        Ok(ObjectRegistration {
            object_id: args.object_id,
            object_name: String::new(),
            object_type: object_type as i32,
            version: String::new(),
            tenant_id: ctx.tenant_id().to_string(),
            namespace: ctx.namespace().to_string(),
            node_id: String::new(),
            grpc_address: args.grpc_address,
            object_category: args.object_category.unwrap_or_default(),
            capabilities: args.capabilities.unwrap_or_default(),
            metadata,
            health_status,
            labels: args.labels.unwrap_or_default(),
            metrics: HashMap::new(),
            last_heartbeat: None,
            created_at: None,
            updated_at: None,
            alias: String::new(),
            max_heartbeat_failures: 3,
            heartbeat_failure_count: 0,
            owner_node_id: String::new(),
        })
    }

    async fn register(&self, ctx: &RequestContext, args: &[u8]) -> Result<Vec<u8>, FacetError> {
        let args: RegisterArgs = Self::parse(args)?;
        let object_id = args.object_id.clone();
        let registration = self.registration_from(ctx, args)?;
        self.object_registry
            .register(ctx, registration)
            .await
            .map_err(Self::backend_error)?;
        debug!(object_id = %object_id, "Object registered");
        Self::encode(&json!({"status": "ok"}))
    }

    async fn unregister(&self, ctx: &RequestContext, args: &[u8]) -> Result<Vec<u8>, FacetError> {
        let args: ObjectKeyArgs = Self::parse(args)?;
        self.object_registry
            .unregister(ctx, &args.object_id, args.object_type)
            .await
            .map_err(Self::backend_error)?;
        debug!(object_id = %args.object_id, "Object unregistered");
        Self::encode(&json!({"status": "ok"}))
    }

    async fn lookup(&self, ctx: &RequestContext, args: &[u8]) -> Result<Vec<u8>, FacetError> {
        let args: ObjectKeyArgs = Self::parse(args)?;
        let found = self
            .object_registry
            .lookup(ctx, &args.object_id, args.object_type)
            .await
            .map_err(Self::backend_error)?;
        match found {
            Some(registration) => {
                debug!(object_id = %args.object_id, "Object found");
                Self::encode(&object_registration_to_json(&registration))
            }
            None => {
                debug!(object_id = %args.object_id, "Object not found");
                Self::encode(&json!({"found": false}))
            }
        }
    }

    async fn discover(&self, ctx: &RequestContext, args: &[u8]) -> Result<Vec<u8>, FacetError> {
        let args: DiscoverArgs = Self::parse(args)?;
        let registrations = self
            .object_registry
            .discover(
                ctx,
                args.object_type,
                args.name,
                args.labels,
                args.health_status,
                args.offset.unwrap_or(0),
                args.limit.unwrap_or(DEFAULT_DISCOVER_LIMIT),
            )
            .await
            .map_err(Self::backend_error)?;
        debug!(count = registrations.len(), "Objects discovered");
        let objects: Vec<Value> = registrations
            .iter()
            .map(object_registration_to_json)
            .collect();
        Self::encode(&json!({"objects": objects}))
    }

    /// Runs one registry operation and records its outcome, labelled with the actor's scope.
    #[instrument(skip(self, args), fields(
        operation = op.as_str(),
        tenant_id = %self.tenant_id,
        namespace = %self.namespace,
    ))]
    async fn handle_registry_operation(
        &self,
        op: Operation,
        args: &[u8],
    ) -> Result<Vec<u8>, FacetError> {
        let ctx = self.request_context()?;
        let result = match op {
            Operation::Register => self.register(&ctx, args).await,
            Operation::Unregister => self.unregister(&ctx, args).await,
            Operation::Lookup => self.lookup(&ctx, args).await,
            Operation::Discover => self.discover(&ctx, args).await,
        };
        let outcome = if result.is_ok() { "ok" } else { "error" };
        metrics::counter!(
            "plexspaces_facet_registry_operations_total",
            "operation" => op.as_str(),
            "outcome" => outcome,
            "tenant_id" => self.tenant_id.clone(),
            "namespace" => self.namespace.clone(),
        )
        .increment(1);
        if let Err(e) = &result {
            error!(error = %e, "registry operation failed");
        }
        result
    }
}

/// Convert ObjectRegistration proto struct to JSON Value
fn object_registration_to_json(reg: &ObjectRegistration) -> Value {
    json!({
        "object_id": reg.object_id,
        "object_name": reg.object_name,
        "object_type": reg.object_type,
        "version": reg.version,
        "tenant_id": reg.tenant_id,
        "namespace": reg.namespace,
        "node_id": reg.node_id,
        "grpc_address": reg.grpc_address,
        "object_category": reg.object_category,
        "capabilities": reg.capabilities,
        "metadata": reg.metadata.as_ref().map(|m| &m.labels),
        "health_status": reg.health_status,
        "labels": reg.labels,
    })
}

#[async_trait]
impl Facet for RegistryFacet {
    fn facet_type(&self) -> &str {
        "registry"
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    async fn on_attach(&mut self, actor_id: &str, config: Value) -> Result<(), FacetError> {
        // Tenant/namespace are injected by the actor (see FacetContainer::attach_with_tenant_context).
        let (tenant_id, namespace) = super::attach_scope("RegistryFacet", &config)?;
        self.tenant_id = tenant_id;
        self.namespace = namespace;
        debug!(actor_id = %actor_id, tenant_id = %self.tenant_id, namespace = %self.namespace, "Registry capability attached to actor");
        Ok(())
    }

    async fn on_detach(&mut self, actor_id: &str) -> Result<(), FacetError> {
        debug!(actor_id = %actor_id, "Registry capability detached from actor");
        Ok(())
    }

    async fn before_method(
        &self,
        method: &str,
        args: &[u8],
        _headers: &HashMap<String, String>,
    ) -> Result<InterceptResult, FacetError> {
        match Operation::from_method(method) {
            Some(op) => {
                let result = self.handle_registry_operation(op, args).await?;
                Ok(InterceptResult::ShortCircuit(result))
            }
            None => Ok(InterceptResult::Continue),
        }
    }

    fn get_state(&self) -> Result<Value, FacetError> {
        Ok(serde_json::json!({}))
    }

    fn get_config(&self) -> Value {
        self.config_value.clone()
    }

    fn get_priority(&self) -> i32 {
        self.priority
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // In-memory object registry for testing
    struct TestObjectRegistry {
        objects: Arc<tokio::sync::RwLock<std::collections::HashMap<String, ObjectRegistration>>>,
    }

    impl TestObjectRegistry {
        fn new() -> Self {
            Self {
                objects: Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
            }
        }
    }

    #[async_trait]
    impl RegistryBackend for TestObjectRegistry {
        async fn register(
            &self,
            _ctx: &RequestContext,
            registration: ObjectRegistration,
        ) -> Result<(), String> {
            let mut objects = self.objects.write().await;
            objects.insert(registration.object_id.clone(), registration);
            Ok(())
        }

        async fn unregister(
            &self,
            _ctx: &RequestContext,
            object_id: &str,
            _object_type: Option<String>,
        ) -> Result<(), String> {
            let mut objects = self.objects.write().await;
            objects.remove(object_id);
            Ok(())
        }

        async fn lookup(
            &self,
            _ctx: &RequestContext,
            object_id: &str,
            _object_type: Option<String>,
        ) -> Result<Option<ObjectRegistration>, String> {
            let objects = self.objects.read().await;
            Ok(objects.get(object_id).cloned())
        }

        async fn discover(
            &self,
            _ctx: &RequestContext,
            _object_type: Option<String>,
            _name: Option<String>,
            _labels: Option<Vec<String>>,
            _health_status: Option<String>,
            offset: usize,
            limit: usize,
        ) -> Result<Vec<ObjectRegistration>, String> {
            let objects = self.objects.read().await;
            let mut v: Vec<ObjectRegistration> = objects.values().cloned().collect();
            v.sort_by(|a, b| a.object_id.cmp(&b.object_id));
            Ok(v.into_iter().skip(offset).take(limit).collect())
        }
    }

    #[tokio::test]
    async fn test_registry_facet_register_lookup() {
        // ARRANGE
        let registry = Arc::new(TestObjectRegistry::new());
        let mut facet = RegistryFacet::new(registry, serde_json::json!({}), 50, false);

        // Attach to actor
        facet
            .on_attach("test-actor", serde_json::json!({"_tenant_id": "tenant-a", "_namespace": "ns-a"}))
            .await
            .unwrap();

        // ACT: Register object
        let register_args = serde_json::json!({
            "object_id": "service-1",
            "object_type": "Service",
            "grpc_address": "http://service-1:50051",
            "metadata": {"version": "1.0.0"}
        });

        let result = facet
            .before_method(
                "register_object",
                serde_json::to_vec(&register_args).unwrap().as_slice(),
                &std::collections::HashMap::new(),
            )
            .await
            .unwrap();

        // ASSERT: Should short-circuit with success
        match result {
            InterceptResult::ShortCircuit(data) => {
                let response: Value = serde_json::from_slice(&data).unwrap();
                assert_eq!(response["status"], "ok");
            }
            _ => panic!("Expected short circuit"),
        }

        // ACT: Lookup object
        let lookup_args = serde_json::json!({
            "object_id": "service-1",
            "object_type": "Service"
        });

        let result = facet
            .before_method(
                "lookup_object",
                serde_json::to_vec(&lookup_args).unwrap().as_slice(),
                &std::collections::HashMap::new(),
            )
            .await
            .unwrap();

        // ASSERT: Should return object
        match result {
            InterceptResult::ShortCircuit(data) => {
                let response: Value = serde_json::from_slice(&data).unwrap();
                assert_eq!(response["object_id"], "service-1");
                assert_eq!(response["grpc_address"], "http://service-1:50051");
            }
            _ => panic!("Expected short circuit"),
        }
    }

    #[tokio::test]
    async fn registering_an_unknown_object_type_is_rejected_instead_of_becoming_an_actor() {
        let registry = Arc::new(TestObjectRegistry::new());
        let mut facet = RegistryFacet::new(registry, serde_json::json!({}), 50, false);
        facet
            .on_attach("test-actor", serde_json::json!({"_tenant_id": "tenant-a", "_namespace": "ns-a"}))
            .await
            .unwrap();
        let args = serde_json::json!({
            "object_id": "typo-1",
            "object_type": "Servce",
            "grpc_address": "http://service-1:50051"
        });

        let error = match facet
            .before_method("register_object", serde_json::to_vec(&args).unwrap().as_slice(), &std::collections::HashMap::new())
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("an unknown object type must fail"),
        };

        assert!(matches!(error, FacetError::InvalidConfig(ref m) if m.contains("Servce")), "{error}");
    }

    #[tokio::test]
    async fn test_registry_facet_unregister() {
        // ARRANGE
        let registry = Arc::new(TestObjectRegistry::new());
        let mut facet = RegistryFacet::new(registry, serde_json::json!({}), 50, false);

        facet
            .on_attach("test-actor", serde_json::json!({"_tenant_id": "tenant-a", "_namespace": "ns-a"}))
            .await
            .unwrap();

        // ACT: Register then unregister
        let register_args = serde_json::json!({
            "object_id": "service-2",
            "object_type": "Service",
            "grpc_address": "http://service-2:50051"
        });

        facet
            .before_method(
                "register_object",
                serde_json::to_vec(&register_args).unwrap().as_slice(),
                &std::collections::HashMap::new(),
            )
            .await
            .unwrap();

        let unregister_args = serde_json::json!({
            "object_id": "service-2",
            "object_type": "Service"
        });

        let result = facet
            .before_method(
                "unregister_object",
                serde_json::to_vec(&unregister_args).unwrap().as_slice(),
                &std::collections::HashMap::new(),
            )
            .await
            .unwrap();

        // ASSERT: Should return success
        match result {
            InterceptResult::ShortCircuit(data) => {
                let response: Value = serde_json::from_slice(&data).unwrap();
                assert_eq!(response["status"], "ok");
            }
            _ => panic!("Expected short circuit"),
        }

        // ACT: Lookup should return not found
        let lookup_args = serde_json::json!({
            "object_id": "service-2",
            "object_type": "Service"
        });

        let result = facet
            .before_method(
                "lookup_object",
                serde_json::to_vec(&lookup_args).unwrap().as_slice(),
                &std::collections::HashMap::new(),
            )
            .await
            .unwrap();

        // ASSERT: Should return not found
        match result {
            InterceptResult::ShortCircuit(data) => {
                let response: Value = serde_json::from_slice(&data).unwrap();
                assert_eq!(response["found"], false);
            }
            _ => panic!("Expected short circuit"),
        }
    }

    #[tokio::test]
    async fn test_registry_facet_discover() {
        // ARRANGE
        let registry = Arc::new(TestObjectRegistry::new());
        let mut facet = RegistryFacet::new(registry, serde_json::json!({}), 50, false);

        facet
            .on_attach("test-actor", serde_json::json!({"_tenant_id": "tenant-a", "_namespace": "ns-a"}))
            .await
            .unwrap();

        // ACT: Register multiple objects
        for i in 1..=3 {
            let register_args = serde_json::json!({
                "object_id": format!("service-{}", i),
                "object_type": "Service",
                "grpc_address": format!("http://service-{}:50051", i)
            });

            facet
                .before_method(
                    "register_object",
                    serde_json::to_vec(&register_args).unwrap().as_slice(),
                    &std::collections::HashMap::new(),
                )
                .await
                .unwrap();
        }

        // ACT: Discover all objects
        let discover_args = serde_json::json!({
            "object_type": "Service",
            "offset": 0,
            "limit": 10
        });

        let result = facet
            .before_method(
                "discover_objects",
                serde_json::to_vec(&discover_args).unwrap().as_slice(),
                &std::collections::HashMap::new(),
            )
            .await
            .unwrap();

        // ASSERT: Should return all objects
        match result {
            InterceptResult::ShortCircuit(data) => {
                let response: Value = serde_json::from_slice(&data).unwrap();
                let objects = response["objects"].as_array().unwrap();
                assert_eq!(objects.len(), 3);
            }
            _ => panic!("Expected short circuit"),
        }
    }

    #[tokio::test]
    async fn test_facet_type() {
        let registry = Arc::new(TestObjectRegistry::new());
        let facet = RegistryFacet::new(registry, serde_json::json!({}), 50, false);
        assert_eq!(facet.facet_type(), "registry");
    }

    #[tokio::test]
    async fn attach_scope_is_stamped_on_registrations() {
        let registry = Arc::new(TestObjectRegistry::new());
        let mut facet = RegistryFacet::new(registry.clone(), serde_json::json!({}), 50, false);
        facet
            .on_attach(
                "a",
                serde_json::json!({"_tenant_id": "tenant-a", "_namespace": "ns-a"}),
            )
            .await
            .unwrap();
        let args = serde_json::json!({"object_id": "svc", "grpc_address": "http://x:1"});

        facet
            .before_method(
                "register_object",
                &serde_json::to_vec(&args).unwrap(),
                &HashMap::new(),
            )
            .await
            .unwrap();

        let stored = registry.objects.read().await;
        assert_eq!(stored["svc"].tenant_id, "tenant-a");
        assert_eq!(stored["svc"].namespace, "ns-a");
    }

    #[tokio::test]
    async fn attach_without_tenant_is_rejected_instead_of_defaulting_to_empty() {
        let mut facet = RegistryFacet::new(
            Arc::new(TestObjectRegistry::new()),
            serde_json::json!({}),
            50,
            false,
        );

        for config in [
            Value::Null,
            serde_json::json!({"_namespace": "ns"}),
            serde_json::json!({"_tenant_id": "", "_namespace": "ns"}),
            serde_json::json!({"_tenant_id": "t"}),
        ] {
            let err = facet.on_attach("a", config).await.unwrap_err();
            assert!(matches!(err, FacetError::InvalidConfig(_)));
        }
    }

    #[tokio::test]
    async fn parse_errors_and_unknown_methods() {
        let facet = RegistryFacet::new(
            Arc::new(TestObjectRegistry::new()),
            serde_json::json!({}),
            50,
            false,
        );

        let bad = facet
            .before_method("lookup_object", b"not json", &HashMap::new())
            .await
            .unwrap_err();
        let other = facet
            .before_method("other", b"", &HashMap::new())
            .await
            .unwrap();

        assert!(matches!(bad, FacetError::InvalidConfig(_)));
        assert!(matches!(other, InterceptResult::Continue));
    }

    #[test]
    fn health_parsing_defaults() {
        assert_eq!(parse_health_status("dead"), HealthStatus::HealthStatusDead);
        assert_eq!(parse_health_status("???"), HealthStatus::HealthStatusUnknown);
    }
}
