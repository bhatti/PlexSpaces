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

//! Distributed Lock Capability Facet
//!
//! ## Purpose
//! Provides distributed lock coordination capabilities to actors as a runtime-attachable facet.
//! This follows the same pattern as KeyValueFacet - actors send messages with specific message types,
//! and the facet intercepts and handles them using the real LockManager backend.
//!
//! ## Design Pattern
//! - **Message Interception**: Facet intercepts messages with types like `"acquire_lock"`, `"release_lock"`, etc.
//! - **Short-Circuit Handling**: Facet handles the operation and returns result without calling the actor
//! - **Works for Rust and WASM**: Both Rust and WASM actors send messages, facet handles them uniformly
//! - **Uses Real Backend**: Wraps any `LockManager` (memory, SQL, Redis, DynamoDB)
//!
//! ## Message Types
//! - `"acquire_lock"`: Acquire a lock with lease duration
//! - `"release_lock"`: Release a lock (requires version)
//! - `"renew_lock"`: Renew a lock lease (heartbeat)
//! - `"try_acquire_lock"`: Non-blocking lock attempt
//! - `"get_lock"`: Get current lock state
//!
//! ## Usage Example
//! ```rust,ignore
//! // Attach LockFacet to actor
//! let lock_facet = LockFacet::new(lock_manager, json!({}), 50);
//! actor.attach_facet(Box::new(lock_facet)).await?;
//!
//! // Actor sends message to acquire lock
//! let msg = Message::json(&json!({
//!     "lock_key": "resource-1",
//!     "holder_id": "actor-1",
//!     "lease_duration_secs": 30
//! }))?.with_message_type("acquire_lock");
//! actor_ref.tell(&ctx, msg).await?;
//! ```

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;

use crate::{Facet, FacetError, InterceptResult};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_keyvalue::locks::{
    AcquireLockOptions, Lock, LockError, LockManager, ReleaseLockOptions, RenewLockOptions,
};
use tracing::{debug, instrument};

/// Convert Lock proto struct to JSON Value (Lock doesn't implement Serialize)
fn lock_to_json(lock: &Lock) -> Value {
    json!({
        "lock_key": lock.lock_key,
        "holder_id": lock.holder_id,
        "version": lock.version,
        "expires_at": lock.expires_at.as_ref().map(|ts| {
            // Convert Timestamp to seconds since epoch (as f64 for precision)
            ts.seconds as f64 + (ts.nanos as f64 / 1_000_000_000.0)
        }),
        "lease_duration_secs": lock.lease_duration_secs,
        "last_heartbeat": lock.last_heartbeat.as_ref().map(|ts| {
            ts.seconds as f64 + (ts.nanos as f64 / 1_000_000_000.0)
        }),
        "metadata": lock.metadata,
        "locked": lock.locked,
    })
}

/// Default priority for LockFacet
pub const LOCK_FACET_DEFAULT_PRIORITY: i32 = 30;

/// Configuration for lock facet
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LockConfig {
    /// Default lease duration in seconds
    pub default_lease_secs: Option<u32>,
}

impl Default for LockConfig {
    fn default() -> Self {
        LockConfig {
            default_lease_secs: Some(30),
        }
    }
}

/// Arguments of `acquire_lock` and `try_acquire_lock`.
#[derive(Deserialize)]
struct AcquireArgs {
    lock_key: String,
    holder_id: String,
    lease_duration_secs: Option<u32>,
    additional_wait_time_ms: Option<u32>,
    refresh_period_ms: Option<u32>,
    metadata: Option<HashMap<String, String>>,
}

/// Arguments of `release_lock`.
#[derive(Deserialize)]
struct ReleaseArgs {
    lock_key: String,
    holder_id: String,
    version: String,
    delete_lock: Option<bool>,
}

/// Arguments of `renew_lock`.
#[derive(Deserialize)]
struct RenewArgs {
    lock_key: String,
    holder_id: String,
    version: String,
    lease_duration_secs: Option<u32>,
}

/// Lock operations the facet answers itself.
const LOCK_METHODS: [&str; 5] = [
    "acquire_lock",
    "release_lock",
    "renew_lock",
    "try_acquire_lock",
    "get_lock",
];

/// Distributed lock capability facet
///
/// ## Purpose
/// Provides distributed lock coordination to actors via message interception.
/// Actors send messages with lock operation types, facet handles them using LockManager.
///
/// ## Tenant isolation
/// Locks are scoped to the tenant and namespace of the actor the facet is attached to. They
/// arrive in the `on_attach` config as `_tenant_id` / `_namespace` (injected by the actor's
/// `attach_facet`); attaching without them is an error.
pub struct LockFacet {
    /// Facet configuration as Value (immutable, for Facet trait)
    config_value: Value,
    /// Facet priority (immutable)
    priority: i32,
    /// Lock manager implementation
    lock_manager: Arc<dyn LockManager>,
    /// Configuration (parsed from config_value)
    config: LockConfig,
    /// Scope of every lock operation; set by `on_attach`
    ctx: Option<RequestContext>,
}

impl LockFacet {
    /// Create a new lock facet
    ///
    /// ## Arguments
    /// * `lock_manager` - Lock manager backend (implements LockManager trait)
    /// * `config` - Facet configuration JSON
    /// * `priority` - Facet priority
    pub fn new(lock_manager: Arc<dyn LockManager>, config: Value, priority: i32) -> Self {
        let lock_config = serde_json::from_value::<LockConfig>(config.clone())
            .unwrap_or_else(|_| LockConfig::default());

        LockFacet {
            config_value: config,
            priority,
            lock_manager,
            config: lock_config,
            ctx: None,
        }
    }

    fn lease_secs(&self, requested: Option<u32>) -> u32 {
        requested.or(self.config.default_lease_secs).unwrap_or(30)
    }

    fn parse<T: serde::de::DeserializeOwned>(args: &[u8]) -> Result<T, FacetError> {
        serde_json::from_slice(args).map_err(|e| FacetError::InvalidConfig(e.to_string()))
    }

    fn encode(value: &Value) -> Result<Vec<u8>, FacetError> {
        serde_json::to_vec(value).map_err(|e| FacetError::InterceptionFailed(e.to_string()))
    }

    fn acquire_options(&self, args: AcquireArgs, wait: bool) -> AcquireLockOptions {
        AcquireLockOptions {
            lock_key: args.lock_key,
            holder_id: args.holder_id,
            lease_duration_secs: self.lease_secs(args.lease_duration_secs),
            additional_wait_time_ms: if wait {
                args.additional_wait_time_ms.unwrap_or(0)
            } else {
                0
            },
            refresh_period_ms: args.refresh_period_ms.unwrap_or(100),
            metadata: args.metadata.unwrap_or_default(),
        }
    }

    async fn acquire(&self, ctx: &RequestContext, args: &[u8]) -> Result<Vec<u8>, FacetError> {
        let options = self.acquire_options(Self::parse(args)?, true);
        let lock = self
            .lock_manager
            .acquire_lock(ctx, options)
            .await
            .map_err(|e| FacetError::InterceptionFailed(e.to_string()))?;
        Self::encode(&lock_to_json(&lock))
    }

    /// Single attempt; contention is an answer (`acquired: false`), not an error.
    async fn try_acquire(&self, ctx: &RequestContext, args: &[u8]) -> Result<Vec<u8>, FacetError> {
        let options = self.acquire_options(Self::parse(args)?, false);
        match self.lock_manager.try_acquire_lock(ctx, options).await {
            Ok(lock) => Self::encode(&lock_to_json(&lock)),
            Err(e @ LockError::LockAlreadyHeld(_)) => {
                Self::encode(&json!({"acquired": false, "reason": e.to_string()}))
            }
            Err(e) => Err(FacetError::InterceptionFailed(e.to_string())),
        }
    }

    async fn renew(&self, ctx: &RequestContext, args: &[u8]) -> Result<Vec<u8>, FacetError> {
        let args: RenewArgs = Self::parse(args)?;
        let options = RenewLockOptions {
            lock_key: args.lock_key,
            holder_id: args.holder_id,
            version: args.version,
            lease_duration_secs: self.lease_secs(args.lease_duration_secs),
            metadata: HashMap::new(),
        };
        let lock = self
            .lock_manager
            .renew_lock(ctx, options)
            .await
            .map_err(|e| FacetError::InterceptionFailed(e.to_string()))?;
        Self::encode(&lock_to_json(&lock))
    }

    async fn release(&self, ctx: &RequestContext, args: &[u8]) -> Result<Vec<u8>, FacetError> {
        let args: ReleaseArgs = Self::parse(args)?;
        let options = ReleaseLockOptions {
            lock_key: args.lock_key,
            holder_id: args.holder_id,
            version: args.version,
            delete_lock: args.delete_lock.unwrap_or(false),
        };
        self.lock_manager
            .release_lock(ctx, options)
            .await
            .map_err(|e| FacetError::InterceptionFailed(e.to_string()))?;
        Self::encode(&json!({"status": "ok"}))
    }

    async fn get(&self, ctx: &RequestContext, args: &[u8]) -> Result<Vec<u8>, FacetError> {
        let lock_key: String = Self::parse(args)?;
        match self.lock_manager.get_lock(ctx, &lock_key).await {
            Ok(Some(lock)) => Self::encode(&lock_to_json(&lock)),
            Ok(None) => Self::encode(&json!({"found": false})),
            Err(e) => Err(FacetError::InterceptionFailed(e.to_string())),
        }
    }

    /// Runs one lock operation and records its outcome, labelled with the actor's scope.
    #[instrument(skip(self, args), fields(
        operation = method,
        tenant_id = self.ctx.as_ref().map(|c| c.tenant_id()).unwrap_or_default(),
        namespace = self.ctx.as_ref().map(|c| c.namespace()).unwrap_or_default(),
    ))]
    async fn handle_lock_operation(
        &self,
        method: &str,
        args: &[u8],
    ) -> Result<Vec<u8>, FacetError> {
        let ctx = self.ctx.as_ref().ok_or_else(|| {
            FacetError::InvalidConfig("LockFacet used before it was attached".to_string())
        })?;
        let result = match method {
            "acquire_lock" => self.acquire(ctx, args).await,
            "try_acquire_lock" => self.try_acquire(ctx, args).await,
            "renew_lock" => self.renew(ctx, args).await,
            "release_lock" => self.release(ctx, args).await,
            "get_lock" => self.get(ctx, args).await,
            other => Err(FacetError::InvalidConfig(format!(
                "unknown lock operation: {other}"
            ))),
        };
        let outcome = if result.is_ok() { "ok" } else { "error" };
        metrics::counter!(
            "plexspaces_facet_locks_operations_total",
            "operation" => LOCK_METHODS.iter().copied().find(|m| *m == method).unwrap_or("unknown"),
            "outcome" => outcome,
            "tenant_id" => ctx.tenant_id().to_string(),
            "namespace" => ctx.namespace().to_string(),
        )
        .increment(1);
        if let Err(e) = &result {
            debug!(error = %e, "lock operation failed");
        }
        result
    }
}

#[async_trait]
impl Facet for LockFacet {
    fn facet_type(&self) -> &str {
        "locks"
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    async fn on_attach(&mut self, actor_id: &str, config: Value) -> Result<(), FacetError> {
        let (tenant_id, namespace) = super::attach_scope("LockFacet", &config)?;
        let ctx = RequestContext::new_without_auth(tenant_id, namespace);
        debug!(actor_id = %actor_id, tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), "LockFacet attached");
        self.ctx = Some(ctx);
        Ok(())
    }

    async fn on_detach(&mut self, actor_id: &str) -> Result<(), FacetError> {
        debug!(actor_id = %actor_id, "LockFacet detached");
        self.ctx = None;
        Ok(())
    }

    async fn before_method(
        &self,
        method: &str,
        args: &[u8],
        _headers: &HashMap<String, String>,
    ) -> Result<InterceptResult, FacetError> {
        if LOCK_METHODS.contains(&method) {
            let result = self.handle_lock_operation(method, args).await?;
            return Ok(InterceptResult::ShortCircuit(result));
        }
        Ok(InterceptResult::Continue)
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
    use plexspaces_keyvalue::locks::MemoryLockManager;

    fn scope(tenant: &str) -> Value {
        serde_json::json!({"_tenant_id": tenant, "_namespace": "ns"})
    }

    #[tokio::test]
    async fn test_lock_facet_acquire_release() {
        // ARRANGE
        let lock_manager = Arc::new(MemoryLockManager::new());
        let mut facet = LockFacet::new(lock_manager, serde_json::json!({}), 50);

        // Attach to actor
        facet.on_attach("test-actor", scope("t1")).await.unwrap();

        // ACT: Acquire lock
        let acquire_args = serde_json::json!({
            "lock_key": "resource-1",
            "holder_id": "actor-1",
            "lease_duration_secs": 30
        });

        let result = facet
            .before_method(
                "acquire_lock",
                serde_json::to_vec(&acquire_args).unwrap().as_slice(),
                &std::collections::HashMap::new(),
            )
            .await
            .unwrap();

        // ASSERT: Should short-circuit with lock data and extract version
        let version = match &result {
            InterceptResult::ShortCircuit(data) => {
                let lock_json: serde_json::Value = serde_json::from_slice(data).unwrap();
                assert_eq!(lock_json["lock_key"], "resource-1");
                assert_eq!(lock_json["holder_id"], "actor-1");
                assert!(!lock_json["version"].as_str().unwrap().is_empty());
                lock_json["version"].as_str().unwrap().to_string()
            }
            _ => panic!("Expected short circuit"),
        };

        // ACT: Release lock

        let release_args_with_version = serde_json::json!({
            "lock_key": "resource-1",
            "holder_id": "actor-1",
            "version": version,
            "delete_lock": false
        });

        let release_result = facet
            .before_method(
                "release_lock",
                serde_json::to_vec(&release_args_with_version)
                    .unwrap()
                    .as_slice(),
                &std::collections::HashMap::new(),
            )
            .await
            .unwrap();

        // ASSERT: Should short-circuit with success
        match release_result {
            InterceptResult::ShortCircuit(data) => {
                let response: Value = serde_json::from_slice(&data).unwrap();
                assert_eq!(response["status"], "ok");
            }
            _ => panic!("Expected short circuit"),
        }
    }

    #[tokio::test]
    async fn test_lock_facet_try_acquire() {
        // ARRANGE
        let lock_manager = Arc::new(MemoryLockManager::new());
        let mut facet = LockFacet::new(lock_manager, serde_json::json!({}), 50);

        facet.on_attach("test-actor", scope("t1")).await.unwrap();

        // ACT: Try acquire (should succeed)
        let try_acquire_args = serde_json::json!({
            "lock_key": "resource-2",
            "holder_id": "actor-2",
            "lease_duration_secs": 30
        });

        let result1 = facet
            .before_method(
                "try_acquire_lock",
                serde_json::to_vec(&try_acquire_args).unwrap().as_slice(),
                &std::collections::HashMap::new(),
            )
            .await
            .unwrap();

        // ASSERT: Should acquire
        match result1 {
            InterceptResult::ShortCircuit(data) => {
                let lock_json: serde_json::Value = serde_json::from_slice(&data).unwrap();
                assert_eq!(lock_json["lock_key"], "resource-2");
            }
            _ => panic!("Expected short circuit"),
        }

        // ACT: A different holder tries the same key (should fail - already held)
        let rival_args = serde_json::json!({
            "lock_key": "resource-2",
            "holder_id": "actor-3",
            "lease_duration_secs": 30
        });
        let result2 = facet
            .before_method(
                "try_acquire_lock",
                serde_json::to_vec(&rival_args).unwrap().as_slice(),
                &std::collections::HashMap::new(),
            )
            .await
            .unwrap();

        // ASSERT: Should return not acquired
        match result2 {
            InterceptResult::ShortCircuit(data) => {
                let response: Value = serde_json::from_slice(&data).unwrap();
                assert_eq!(response["acquired"], false);
            }
            _ => panic!("Expected short circuit"),
        }
    }

    #[tokio::test]
    async fn test_lock_facet_get_lock() {
        // ARRANGE
        let lock_manager = Arc::new(MemoryLockManager::new());
        let mut facet = LockFacet::new(lock_manager, serde_json::json!({}), 50);

        facet.on_attach("test-actor", scope("t1")).await.unwrap();

        // ACT: Get lock that doesn't exist
        let get_args = serde_json::json!("resource-3");
        let result = facet
            .before_method(
                "get_lock",
                serde_json::to_vec(&get_args).unwrap().as_slice(),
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

        // ACT: Acquire lock, then get it
        let acquire_args = serde_json::json!({
            "lock_key": "resource-3",
            "holder_id": "actor-3",
            "lease_duration_secs": 30
        });

        facet
            .before_method(
                "acquire_lock",
                serde_json::to_vec(&acquire_args).unwrap().as_slice(),
                &std::collections::HashMap::new(),
            )
            .await
            .unwrap();

        let result = facet
            .before_method(
                "get_lock",
                serde_json::to_vec(&get_args).unwrap().as_slice(),
                &std::collections::HashMap::new(),
            )
            .await
            .unwrap();

        // ASSERT: Should return lock
        match result {
            InterceptResult::ShortCircuit(data) => {
                let lock_json: serde_json::Value = serde_json::from_slice(&data).unwrap();
                assert_eq!(lock_json["lock_key"], "resource-3");
                assert_eq!(lock_json["holder_id"], "actor-3");
            }
            _ => panic!("Expected short circuit"),
        }
    }

    #[tokio::test]
    async fn test_facet_type() {
        let lock_manager = Arc::new(MemoryLockManager::new());
        let facet = LockFacet::new(lock_manager, serde_json::json!({}), 50);
        assert_eq!(facet.facet_type(), "locks");
    }

    #[tokio::test]
    async fn test_lock_facet_renew_lock() {
        // ARRANGE
        let lock_manager = Arc::new(MemoryLockManager::new());
        let mut facet = LockFacet::new(lock_manager, serde_json::json!({}), 50);
        facet.on_attach("test-actor", scope("t1")).await.unwrap();

        // ACT: Acquire lock first
        let acquire_args = serde_json::json!({
            "lock_key": "resource-4",
            "holder_id": "actor-4",
            "lease_duration_secs": 30
        });

        let acquire_result = facet
            .before_method(
                "acquire_lock",
                serde_json::to_vec(&acquire_args).unwrap().as_slice(),
                &std::collections::HashMap::new(),
            )
            .await
            .unwrap();

        let lock_json: serde_json::Value = match acquire_result {
            InterceptResult::ShortCircuit(data) => serde_json::from_slice(&data).unwrap(),
            _ => panic!("Expected short circuit"),
        };
        let version = lock_json["version"].as_str().unwrap().to_string();

        // ACT: Renew lock
        let renew_args = serde_json::json!({
            "lock_key": "resource-4",
            "holder_id": "actor-4",
            "version": version,
            "lease_duration_secs": 60
        });

        let result = facet
            .before_method(
                "renew_lock",
                serde_json::to_vec(&renew_args).unwrap().as_slice(),
                &std::collections::HashMap::new(),
            )
            .await
            .unwrap();

        // ASSERT: Should return renewed lock with new version
        match result {
            InterceptResult::ShortCircuit(data) => {
                let renewed_lock_json: serde_json::Value = serde_json::from_slice(&data).unwrap();
                assert_eq!(renewed_lock_json["lock_key"], "resource-4");
                assert_eq!(renewed_lock_json["lease_duration_secs"], 60);
                assert_ne!(
                    renewed_lock_json["version"].as_str().unwrap(),
                    version.as_str()
                ); // Version should change
            }
            _ => panic!("Expected short circuit"),
        }
    }

    #[tokio::test]
    async fn test_lock_facet_renew_lock_version_mismatch() {
        // ARRANGE
        let lock_manager = Arc::new(MemoryLockManager::new());
        let mut facet = LockFacet::new(lock_manager, serde_json::json!({}), 50);
        facet.on_attach("test-actor", scope("t1")).await.unwrap();

        // ACT: Try to renew with wrong version
        let renew_args = serde_json::json!({
            "lock_key": "resource-5",
            "holder_id": "actor-5",
            "version": "wrong-version",
            "lease_duration_secs": 60
        });

        let result = facet
            .before_method(
                "renew_lock",
                serde_json::to_vec(&renew_args).unwrap().as_slice(),
                &std::collections::HashMap::new(),
            )
            .await;

        // ASSERT: Should return error
        assert!(matches!(result, Err(FacetError::InterceptionFailed(_))));
    }

    #[tokio::test]
    async fn test_lock_facet_release_lock_version_mismatch() {
        // ARRANGE
        let lock_manager = Arc::new(MemoryLockManager::new());
        let mut facet = LockFacet::new(lock_manager, serde_json::json!({}), 50);
        facet.on_attach("test-actor", scope("t1")).await.unwrap();

        // ACT: Acquire lock first
        let acquire_args = serde_json::json!({
            "lock_key": "resource-6",
            "holder_id": "actor-6",
            "lease_duration_secs": 30
        });

        facet
            .before_method(
                "acquire_lock",
                serde_json::to_vec(&acquire_args).unwrap().as_slice(),
                &std::collections::HashMap::new(),
            )
            .await
            .unwrap();

        // ACT: Try to release with wrong version
        let release_args = serde_json::json!({
            "lock_key": "resource-6",
            "holder_id": "actor-6",
            "version": "wrong-version",
            "delete_lock": false
        });

        let result = facet
            .before_method(
                "release_lock",
                serde_json::to_vec(&release_args).unwrap().as_slice(),
                &std::collections::HashMap::new(),
            )
            .await;

        // ASSERT: Should return error
        assert!(matches!(result, Err(FacetError::InterceptionFailed(_))));
    }

    #[tokio::test]
    async fn test_lock_facet_invalid_message_type() {
        // ARRANGE
        let lock_manager = Arc::new(MemoryLockManager::new());
        let mut facet = LockFacet::new(lock_manager, serde_json::json!({}), 50);
        facet.on_attach("test-actor", scope("t1")).await.unwrap();

        // ACT: Send non-lock message
        let result = facet
            .before_method("other_message", b"{}", &std::collections::HashMap::new())
            .await
            .unwrap();

        // ASSERT: Should continue (not short-circuit)
        match result {
            InterceptResult::Continue => {
                // Expected - facet doesn't handle this message type
            }
            _ => panic!("Expected Continue for non-lock messages"),
        }
    }

    #[tokio::test]
    async fn test_lock_facet_invalid_json() {
        // ARRANGE
        let lock_manager = Arc::new(MemoryLockManager::new());
        let mut facet = LockFacet::new(lock_manager, serde_json::json!({}), 50);
        facet.on_attach("test-actor", scope("t1")).await.unwrap();

        // ACT: Send invalid JSON
        let result = facet
            .before_method(
                "acquire_lock",
                b"invalid json",
                &std::collections::HashMap::new(),
            )
            .await;

        // ASSERT: Should return error
        assert!(matches!(result, Err(FacetError::InvalidConfig(_))));
    }

    #[tokio::test]
    async fn test_lock_facet_config_priority() {
        // ARRANGE: Create facet with custom priority
        let lock_manager = Arc::new(MemoryLockManager::new());
        let facet = LockFacet::new(lock_manager, serde_json::json!({}), 75);

        // ASSERT: Priority should be set correctly
        assert_eq!(facet.get_priority(), 75);
    }

    #[tokio::test]
    async fn test_lock_facet_default_lease_duration() {
        // ARRANGE: Create facet with default lease duration in config
        let lock_manager = Arc::new(MemoryLockManager::new());
        let config = serde_json::json!({
            "default_lease_secs": 60
        });
        let mut facet = LockFacet::new(lock_manager, config, 50);
        facet.on_attach("test-actor", scope("t1")).await.unwrap();

        // ACT: Acquire lock without specifying lease_duration_secs
        let acquire_args = serde_json::json!({
            "lock_key": "resource-7",
            "holder_id": "actor-7"
            // No lease_duration_secs - should use default
        });

        let result = facet
            .before_method(
                "acquire_lock",
                serde_json::to_vec(&acquire_args).unwrap().as_slice(),
                &std::collections::HashMap::new(),
            )
            .await
            .unwrap();

        // ASSERT: Should use default lease duration
        match result {
            InterceptResult::ShortCircuit(data) => {
                let lock_json: serde_json::Value = serde_json::from_slice(&data).unwrap();
                assert_eq!(lock_json["lease_duration_secs"], 60); // Should use default from config
            }
            _ => panic!("Expected short circuit"),
        }
    }

    async fn acquire_as(facet: &LockFacet, holder: &str) -> Result<InterceptResult, FacetError> {
        let args = serde_json::json!({"lock_key": "shared", "holder_id": holder});
        facet
            .before_method(
                "try_acquire_lock",
                serde_json::to_vec(&args).unwrap().as_slice(),
                &HashMap::new(),
            )
            .await
    }

    #[tokio::test]
    async fn attach_without_scope_is_rejected() {
        let mut facet = LockFacet::new(Arc::new(MemoryLockManager::new()), Value::Null, 50);
        let err = facet.on_attach("a", serde_json::json!({})).await.unwrap_err();
        assert!(matches!(err, FacetError::InvalidConfig(_)), "{err}");
        let unattached = acquire_as(&facet, "a").await;
        assert!(
            matches!(&unattached, Err(FacetError::InvalidConfig(m))
                if m == "LockFacet used before it was attached"),
            "unattached facet must not run: {unattached:?}"
        );

        let empty_tenant = serde_json::json!({"_tenant_id": "", "_namespace": "ns"});
        let err = facet.on_attach("a", empty_tenant).await.unwrap_err();
        assert!(matches!(err, FacetError::InvalidConfig(_)), "{err}");
    }

    #[tokio::test]
    async fn locks_are_scoped_to_the_attached_tenant() {
        let manager = Arc::new(MemoryLockManager::new());
        let mut tenant_a = LockFacet::new(manager.clone(), Value::Null, 50);
        let mut tenant_b = LockFacet::new(manager, Value::Null, 50);
        tenant_a.on_attach("a", scope("tenant-a")).await.unwrap();
        tenant_b.on_attach("b", scope("tenant-b")).await.unwrap();

        for (facet, holder) in [(&tenant_a, "a"), (&tenant_b, "b")] {
            let InterceptResult::ShortCircuit(data) = acquire_as(facet, holder).await.unwrap()
            else {
                panic!("expected short circuit");
            };
            let reply: Value = serde_json::from_slice(&data).unwrap();
            assert_eq!(reply["holder_id"], holder, "same key, different tenant, no contention");
        }
    }
}
