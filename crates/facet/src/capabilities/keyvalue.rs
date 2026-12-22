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

//! Key-value facet: lets an actor use a [`KeyValueStore`] through messages.
//!
//! `KeyValueFacet::new` uses an in-memory store; pass a durable backend (for example
//! `plexspaces_keyvalue::ddb::DynamoDBKVStore`) with [`KeyValueFacet::with_store`].

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

use crate::{Facet, FacetError, InterceptResult};
use plexspaces_common::{RequestContext, RequestContextExt};

/// Key-value store facet
pub struct KeyValueFacet {
    /// Facet configuration as Value (immutable, for Facet trait)
    config_value: Value,
    /// Facet priority (immutable)
    priority: i32,
    /// Store implementation
    store: Arc<dyn KeyValueStore>,
    /// Configuration (parsed from config_value)
    config: KeyValueConfig,
    /// Metrics
    metrics: Arc<RwLock<KeyValueMetrics>>,
    /// Request scope (tenant/namespace of the owning actor); set by `on_attach`
    ctx: Option<RequestContext>,
}

/// Default priority for KeyValueFacet
pub const KEYVALUE_FACET_DEFAULT_PRIORITY: i32 = 30;

/// Configuration for key-value store facet
///
/// Every field has a default, so `{}` is a valid configuration; unknown keys are ignored.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct KeyValueConfig {
    /// Store type (only "memory" is built in; use `KeyValueFacet::with_store` for others)
    pub store_type: String,
    /// Connection string (if applicable)
    pub connection_string: Option<String>,
    /// Default TTL for keys
    pub default_ttl: Option<u64>,
    /// Enable caching
    pub enable_cache: bool,
    /// Cache size
    pub cache_size: usize,
}

impl Default for KeyValueConfig {
    fn default() -> Self {
        KeyValueConfig {
            store_type: "memory".to_string(),
            connection_string: None,
            default_ttl: None,
            enable_cache: true,
            cache_size: 1000,
        }
    }
}

#[derive(Default)]
struct KeyValueMetrics {
    gets: u64,
    sets: u64,
    deletes: u64,
    hits: u64,
    misses: u64,
}

// Re-export the unified KeyValueStore trait from common crate.
// This ensures a single trait definition across core, facet, and keyvalue crates.
pub use plexspaces_common::{KeyValueStore, KeyValueStoreError, KeyValueStoreResult};

/// In-memory key-value store (used as default backend for KeyValueFacet)
struct MemoryStore {
    data: Arc<RwLock<HashMap<String, Vec<u8>>>>,
}

#[async_trait]
impl KeyValueStore for MemoryStore {
    async fn get(
        &self,
        _ctx: &plexspaces_common::RequestContext,
        key: &str,
    ) -> KeyValueStoreResult<Option<Vec<u8>>> {
        Ok(self.data.read().await.get(key).cloned())
    }

    async fn put(
        &self,
        _ctx: &plexspaces_common::RequestContext,
        key: &str,
        value: Vec<u8>,
    ) -> KeyValueStoreResult<()> {
        self.data.write().await.insert(key.to_string(), value);
        Ok(())
    }

    async fn put_with_ttl(
        &self,
        _ctx: &plexspaces_common::RequestContext,
        key: &str,
        value: Vec<u8>,
        _ttl: std::time::Duration,
    ) -> KeyValueStoreResult<()> {
        // In-memory store ignores TTL (no background expiry thread)
        self.data.write().await.insert(key.to_string(), value);
        Ok(())
    }

    async fn delete(
        &self,
        _ctx: &plexspaces_common::RequestContext,
        key: &str,
    ) -> KeyValueStoreResult<()> {
        self.data.write().await.remove(key);
        Ok(())
    }

    async fn exists(
        &self,
        _ctx: &plexspaces_common::RequestContext,
        key: &str,
    ) -> KeyValueStoreResult<bool> {
        Ok(self.data.read().await.contains_key(key))
    }

    async fn list_keys(
        &self,
        _ctx: &plexspaces_common::RequestContext,
        prefix: &str,
    ) -> KeyValueStoreResult<Vec<String>> {
        Ok(self
            .data
            .read()
            .await
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect())
    }

    async fn cas(
        &self,
        _ctx: &plexspaces_common::RequestContext,
        key: &str,
        expected: Option<Vec<u8>>,
        new_value: Vec<u8>,
    ) -> KeyValueStoreResult<bool> {
        let mut data = self.data.write().await;
        let current = data.get(key).cloned();
        if current == expected {
            data.insert(key.to_string(), new_value);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    async fn increment(
        &self,
        _ctx: &plexspaces_common::RequestContext,
        key: &str,
        delta: i64,
    ) -> KeyValueStoreResult<i64> {
        let mut data = self.data.write().await;
        let current: i64 = data
            .get(key)
            .and_then(|v| String::from_utf8(v.clone()).ok())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let new_val = current + delta;
        data.insert(key.to_string(), new_val.to_string().into_bytes());
        Ok(new_val)
    }

    async fn get_ttl(
        &self,
        _ctx: &plexspaces_common::RequestContext,
        _key: &str,
    ) -> KeyValueStoreResult<Option<std::time::Duration>> {
        Ok(None)
    }

    async fn multi_get(
        &self,
        ctx: &plexspaces_common::RequestContext,
        keys: &[&str],
    ) -> KeyValueStoreResult<Vec<Option<Vec<u8>>>> {
        let mut results = Vec::with_capacity(keys.len());
        for k in keys {
            results.push(self.get(ctx, k).await?);
        }
        Ok(results)
    }

    async fn multi_put(
        &self,
        ctx: &plexspaces_common::RequestContext,
        pairs: &[(&str, Vec<u8>)],
    ) -> KeyValueStoreResult<()> {
        for (k, v) in pairs {
            self.put(ctx, k, v.clone()).await?;
        }
        Ok(())
    }
}

/// Reads the facet configuration; `null` means "all defaults", anything malformed is an error.
fn parse_config(config: &Value) -> Result<KeyValueConfig, FacetError> {
    if config.is_null() {
        return Ok(KeyValueConfig::default());
    }
    serde_json::from_value(config.clone())
        .map_err(|e| FacetError::InvalidConfig(format!("invalid keyvalue configuration: {e}")))
}

/// Decodes a JSON operation argument.
fn decode<T: serde::de::DeserializeOwned>(args: &[u8]) -> Result<T, FacetError> {
    serde_json::from_slice(args).map_err(|e| FacetError::InvalidConfig(e.to_string()))
}

/// Encodes an operation result.
fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, FacetError> {
    serde_json::to_vec(value).map_err(|e| FacetError::InterceptionFailed(e.to_string()))
}

fn backend_error(e: KeyValueStoreError) -> FacetError {
    FacetError::InterceptionFailed(e.to_string())
}

#[derive(Deserialize)]
struct SetArgs {
    key: String,
    value: Vec<u8>,
    ttl: Option<u64>,
}

impl KeyValueFacet {
    /// Create a key-value facet with the built-in in-memory store.
    ///
    /// ## Errors
    /// [`FacetError::InvalidConfig`] when `config` does not parse as [`KeyValueConfig`] or names
    /// a store type other than `"memory"`.
    pub fn new(config: Value, priority: i32) -> Result<Self, FacetError> {
        let kv_config = parse_config(&config)?;
        Self::with_config_internal(kv_config, config, priority)
    }

    /// Builds the store named by `config.store_type`, then the facet around it.
    fn with_config_internal(
        config: KeyValueConfig,
        config_value: Value,
        priority: i32,
    ) -> Result<Self, FacetError> {
        let store: Arc<dyn KeyValueStore> = match config.store_type.as_str() {
            "memory" => Arc::new(MemoryStore {
                data: Arc::new(RwLock::new(HashMap::new())),
            }),
            other => {
                return Err(FacetError::InvalidConfig(format!(
                    "Unknown store type: {other}"
                )))
            }
        };
        Ok(Self::build(store, config, config_value, priority))
    }

    /// The single place a facet value is assembled.
    fn build(
        store: Arc<dyn KeyValueStore>,
        config: KeyValueConfig,
        config_value: Value,
        priority: i32,
    ) -> Self {
        KeyValueFacet {
            config_value,
            priority,
            store,
            config,
            metrics: Arc::new(RwLock::new(KeyValueMetrics::default())),
            ctx: None,
        }
    }

    /// Create a key-value facet backed by `store` (any [`KeyValueStore`] implementation).
    ///
    /// ## Errors
    /// [`FacetError::InvalidConfig`] when `config` does not parse as [`KeyValueConfig`].
    pub fn with_store(
        store: Arc<dyn KeyValueStore>,
        config: Value,
        priority: i32,
    ) -> Result<Self, FacetError> {
        let kv_config = parse_config(&config)?;
        Ok(Self::build(store, kv_config, config, priority))
    }

    /// Create with specific configuration
    pub fn with_config(config: KeyValueConfig) -> Result<Self, FacetError> {
        let config_value =
            serde_json::to_value(&config).map_err(|e| FacetError::InvalidConfig(e.to_string()))?;
        Self::with_config_internal(config, config_value, KEYVALUE_FACET_DEFAULT_PRIORITY)
    }

    /// Runs one `kv_*` operation under the owning actor's tenant and namespace.
    async fn handle_kv_operation(&self, method: &str, args: &[u8]) -> Result<Vec<u8>, FacetError> {
        let ctx = self.ctx.as_ref().ok_or_else(|| {
            FacetError::InvalidConfig("KeyValueFacet used before it was attached".to_string())
        })?;
        match method {
            "kv_get" => self.get(ctx, args).await,
            "kv_set" => self.set(ctx, args).await,
            "kv_delete" => self.delete(ctx, args).await,
            "kv_exists" => self.exists(ctx, args).await,
            "kv_list" => self.list(ctx, args).await,
            other => Err(FacetError::InvalidConfig(format!(
                "unknown keyvalue operation: {other}"
            ))),
        }
    }

    async fn get(&self, ctx: &RequestContext, args: &[u8]) -> Result<Vec<u8>, FacetError> {
        let key: String = decode(args)?;
        let found = self.store.get(ctx, &key).await.map_err(backend_error)?;
        let mut metrics = self.metrics.write().await;
        metrics.gets += 1;
        match found {
            Some(value) => {
                metrics.hits += 1;
                Ok(value)
            }
            None => {
                metrics.misses += 1;
                Ok(vec![])
            }
        }
    }

    async fn set(&self, ctx: &RequestContext, args: &[u8]) -> Result<Vec<u8>, FacetError> {
        let args: SetArgs = decode(args)?;
        self.metrics.write().await.sets += 1;
        match args.ttl.or(self.config.default_ttl) {
            Some(ttl_secs) => {
                let ttl = std::time::Duration::from_secs(ttl_secs);
                self.store
                    .put_with_ttl(ctx, &args.key, args.value, ttl)
                    .await
            }
            None => self.store.put(ctx, &args.key, args.value).await,
        }
        .map_err(backend_error)?;
        Ok(vec![])
    }

    async fn delete(&self, ctx: &RequestContext, args: &[u8]) -> Result<Vec<u8>, FacetError> {
        let key: String = decode(args)?;
        self.metrics.write().await.deletes += 1;
        self.store.delete(ctx, &key).await.map_err(backend_error)?;
        encode(&true)
    }

    async fn exists(&self, ctx: &RequestContext, args: &[u8]) -> Result<Vec<u8>, FacetError> {
        let key: String = decode(args)?;
        let exists = self.store.exists(ctx, &key).await.map_err(backend_error)?;
        encode(&exists)
    }

    async fn list(&self, ctx: &RequestContext, args: &[u8]) -> Result<Vec<u8>, FacetError> {
        let prefix: String = decode(args)?;
        let keys = self
            .store
            .list_keys(ctx, &prefix)
            .await
            .map_err(backend_error)?;
        encode(&keys)
    }
}

#[async_trait]
impl Facet for KeyValueFacet {
    fn facet_type(&self) -> &str {
        "keyvalue" // Capability facets use simple names, namespace/contract in metadata if needed
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    async fn on_attach(&mut self, actor_id: &str, config: Value) -> Result<(), FacetError> {
        let (tenant_id, namespace) = super::attach_scope("KeyValueFacet", &config)?;
        tracing::debug!(actor_id = %actor_id, tenant_id = %tenant_id, namespace = %namespace, "KeyValueFacet attached");
        self.ctx = Some(RequestContext::new_without_auth(tenant_id, namespace));
        Ok(())
    }

    async fn on_detach(&mut self, actor_id: &str) -> Result<(), FacetError> {
        // Log metrics before detaching
        let metrics = self.metrics.read().await;
        let hit_rate = if metrics.gets > 0 {
            (metrics.hits as f64 / metrics.gets as f64) * 100.0
        } else {
            0.0
        };
        tracing::debug!(
            actor_id = %actor_id,
            gets = metrics.gets,
            sets = metrics.sets,
            deletes = metrics.deletes,
            hit_rate = %format!("{:.2}%", hit_rate),
            "KeyValue metrics on detach"
        );
        self.ctx = None;
        Ok(())
    }

    async fn before_method(
        &self,
        method: &str,
        args: &[u8],
        _headers: &std::collections::HashMap<String, String>,
    ) -> Result<InterceptResult, FacetError> {
        // Intercept KV operations
        if method.starts_with("kv_") {
            let result = self.handle_kv_operation(method, args).await?;
            return Ok(InterceptResult::ShortCircuit(result));
        }
        Ok(InterceptResult::Continue)
    }

    fn get_state(&self) -> Result<Value, FacetError> {
        // Return metrics as state
        let metrics = self
            .metrics
            .try_read()
            .map_err(|_| FacetError::InterceptionFailed("Failed to read metrics".to_string()))?;

        Ok(serde_json::json!({
            "gets": metrics.gets,
            "sets": metrics.sets,
            "deletes": metrics.deletes,
            "hits": metrics.hits,
            "misses": metrics.misses,
            "hit_rate": if metrics.gets > 0 {
                metrics.hits as f64 / metrics.gets as f64
            } else {
                0.0
            }
        }))
    }

    fn get_config(&self) -> Value {
        self.config_value.clone()
    }

    fn get_priority(&self) -> i32 {
        self.priority
    }
}

// Note: CapabilityFacet trait removed - capabilities are just facets.
// If namespace/contract information is needed, store in facet metadata/config.
// Namespace: "wasi:keyvalue", Contract: "store"

#[cfg(test)]
mod tests {
    use super::*;

    fn scope() -> Value {
        serde_json::json!({"_tenant_id": "tenant-a", "_namespace": "ns-a"})
    }

    async fn call(facet: &KeyValueFacet, method: &str, args: &Value) -> Vec<u8> {
        match facet
            .before_method(method, &serde_json::to_vec(args).unwrap(), &HashMap::new())
            .await
            .unwrap()
        {
            InterceptResult::ShortCircuit(data) => data,
            other => panic!("expected short circuit, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_keyvalue_facet() {
        let mut facet = KeyValueFacet::new(serde_json::json!({}), 50).unwrap();
        facet.on_attach("test-actor", scope()).await.unwrap();

        let set = serde_json::json!({"key": "test_key", "value": vec![1, 2, 3], "ttl": null});
        assert!(call(&facet, "kv_set", &set).await.is_empty());
        let value = call(&facet, "kv_get", &serde_json::json!("test_key")).await;
        assert_eq!(value, vec![1, 2, 3]);

        let state = facet.get_state().unwrap();
        assert_eq!(state["sets"], 1);
        assert_eq!(state["gets"], 1);
        assert_eq!(state["hits"], 1);
    }

    #[tokio::test]
    async fn exists_list_and_delete_round_trip() {
        let mut facet = KeyValueFacet::new(Value::Null, 50).unwrap();
        facet.on_attach("a", scope()).await.unwrap();
        let set = serde_json::json!({"key": "p/k", "value": vec![1], "ttl": 30});
        call(&facet, "kv_set", &set).await;

        assert_eq!(
            call(&facet, "kv_exists", &serde_json::json!("p/k")).await,
            b"true"
        );
        assert_eq!(
            call(&facet, "kv_list", &serde_json::json!("p/")).await,
            br#"["p/k"]"#
        );
        assert_eq!(
            call(&facet, "kv_delete", &serde_json::json!("p/k")).await,
            b"true"
        );
        assert_eq!(
            call(&facet, "kv_exists", &serde_json::json!("p/k")).await,
            b"false"
        );
        assert!(call(&facet, "kv_get", &serde_json::json!("p/k"))
            .await
            .is_empty());
        assert_eq!(facet.get_state().unwrap()["misses"], 1);
    }

    #[tokio::test]
    async fn unknown_operation_and_unattached_use_are_errors() {
        let mut facet = KeyValueFacet::new(serde_json::json!({}), 50).unwrap();
        let before = facet
            .before_method("kv_get", b"\"k\"", &HashMap::new())
            .await;
        assert!(matches!(before, Err(FacetError::InvalidConfig(_))));

        facet.on_attach("a", scope()).await.unwrap();
        let unknown = facet.before_method("kv_nope", b"{}", &HashMap::new()).await;
        assert!(matches!(unknown, Err(FacetError::InvalidConfig(_))));
        facet.on_detach("a").await.unwrap();
        let detached = facet
            .before_method("kv_get", b"\"k\"", &HashMap::new())
            .await;
        assert!(matches!(detached, Err(FacetError::InvalidConfig(_))));
    }

    #[tokio::test]
    async fn attach_requires_non_empty_tenant_and_a_namespace() {
        for config in [
            Value::Null,
            serde_json::json!({}),
            serde_json::json!({"_tenant_id": "", "_namespace": "ns"}),
            serde_json::json!({"_tenant_id": "t"}),
        ] {
            let mut facet = KeyValueFacet::new(serde_json::json!({}), 50).unwrap();
            assert!(matches!(
                facet.on_attach("a", config).await,
                Err(FacetError::InvalidConfig(_))
            ));
        }
        let mut facet = KeyValueFacet::new(serde_json::json!({}), 50).unwrap();
        let empty_namespace = serde_json::json!({"_tenant_id": "t", "_namespace": ""});
        assert!(facet.on_attach("a", empty_namespace).await.is_ok());
    }

    #[tokio::test]
    async fn with_store_uses_the_supplied_backend() {
        let backend = Arc::new(MemoryStore {
            data: Arc::new(RwLock::new(HashMap::new())),
        });
        let mut facet =
            KeyValueFacet::with_store(backend.clone(), serde_json::json!({}), 50).unwrap();
        facet.on_attach("a", scope()).await.unwrap();
        let set = serde_json::json!({"key": "k", "value": vec![7], "ttl": null});

        call(&facet, "kv_set", &set).await;

        let ctx = RequestContext::new_without_auth("tenant-a".to_string(), "ns-a".to_string());
        assert_eq!(backend.get(&ctx, "k").await.unwrap(), Some(vec![7]));
    }

    #[test]
    fn unknown_store_type_is_rejected() {
        let config = KeyValueConfig {
            store_type: "dynamodb".to_string(),
            ..KeyValueConfig::default()
        };
        assert!(matches!(
            KeyValueFacet::with_config(config),
            Err(FacetError::InvalidConfig(_))
        ));
        assert!(matches!(
            KeyValueFacet::new(serde_json::json!({"store_type": "dynamodb"}), 1),
            Err(FacetError::InvalidConfig(_))
        ));
    }

    #[test]
    fn malformed_config_is_an_error_not_silently_defaulted() {
        let bad_type = serde_json::json!({"cache_size": "many"});
        assert!(matches!(
            KeyValueFacet::new(bad_type.clone(), 1),
            Err(FacetError::InvalidConfig(_))
        ));
        let store = Arc::new(MemoryStore {
            data: Arc::new(RwLock::new(HashMap::new())),
        });
        assert!(matches!(
            KeyValueFacet::with_store(store, bad_type, 1),
            Err(FacetError::InvalidConfig(_))
        ));
    }

    #[test]
    fn test_facet_type() {
        let facet = KeyValueFacet::new(serde_json::json!({}), 50).unwrap();
        assert_eq!(facet.facet_type(), "keyvalue");
        assert_eq!(facet.get_priority(), 50);
    }
}
