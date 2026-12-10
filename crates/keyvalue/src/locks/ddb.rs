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

//! DynamoDB-based lock manager implementation.
//!
//! ## Purpose
//! DynamoDB backend for distributed lock/lease coordination
//! with proper tenant isolation, version-based optimistic locking, and comprehensive observability.
//!
//! ## Design
//! - **Composite Partition Key**: `{tenant_id}#{namespace}#{lock_key}` for tenant isolation
//! - **Conditional writes**: Acquire, renew and release are single atomic operations
//! - **TTL support**: Uses DynamoDB TTL for automatic expiration cleanup
//! - **Auto-table creation**: Creates table with proper schema on initialization
//! - **Extensible schema**: Metadata is a JSON string
//!
//! ## Table Schema
//! ```text
//! Partition Key: pk = "{tenant_id}#{namespace}#{lock_key}"
//! Sort Key: sk = "LOCK" (for future extensibility)
//! Attributes:
//!   - holder_id: String (current lock holder)
//!   - version: String (ULID for optimistic locking)
//!   - expires_at: Number (UNIX timestamp in seconds)
//!   - lease_duration_secs: Number
//!   - last_heartbeat: Number (UNIX timestamp)
//!   - locked: Number (1 = locked, 0 = unlocked)
//!   - metadata: String (JSON-encoded)
//!   - ttl: Number (DynamoDB TTL attribute, expires_at + buffer)
//! ```
//!
//! ## Observability
//! Operations are traced with tenant, namespace, lock key and holder fields.

use crate::locks::error::require_tenant;
use crate::locks::codec::{decode_metadata, encode_metadata, timestamp};
use crate::locks::{
    AcquireLockOptions, Lock, LockError, LockManager, LockResult, ReleaseLockOptions,
    RenewLockOptions,
};
use async_trait::async_trait;
use crate::ddb_client::condition_failed;
use aws_sdk_dynamodb::{types::AttributeValue, Client as DynamoDbClient};
use chrono::Utc;
use plexspaces_common::{decode_key_segment, key_segment, RequestContext, RequestContextExt};
use std::collections::HashMap;
use tracing::instrument;
use ulid::Ulid;

/// DynamoDB lock manager.
///
/// ## Example
/// ```rust,no_run
/// use plexspaces_keyvalue::locks::{AcquireLockOptions, LockManager, ddb::DynamoDBLockManager};
/// use plexspaces_common::{RequestContext, RequestContextExt};
///
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let manager = DynamoDBLockManager::new(
///     "us-east-1".to_string(),
///     "plexspaces-locks".to_string(),
///     Some("http://localhost:8000".to_string()), // For local testing
/// ).await?;
///
/// let ctx = RequestContext::new_without_auth("tenant-1".to_string(), "namespace-1".to_string());
/// let lock = manager.acquire_lock(&ctx, AcquireLockOptions {
///     lock_key: "resource".to_string(),
///     holder_id: "node-1".to_string(),
///     lease_duration_secs: 30,
///     additional_wait_time_ms: 0,
///     refresh_period_ms: 100,
///     metadata: Default::default(),
/// }).await?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct DynamoDBLockManager {
    /// DynamoDB client
    client: DynamoDbClient,
    /// Table name
    table_name: String,
}

impl DynamoDBLockManager {
    /// Create a new DynamoDB lock manager.
    ///
    /// ## Arguments
    /// * `region` - AWS region (e.g., "us-east-1")
    /// * `table_name` - DynamoDB table name
    /// * `endpoint_url` - Optional endpoint URL (for DynamoDB Local testing)
    ///
    /// ## Behavior
    /// - Creates table if it doesn't exist (idempotent)
    /// - Sets up TTL for automatic expiration cleanup
    ///
    /// ## Returns
    /// DynamoDBLockManager or error if table creation fails
    #[instrument(skip(region, table_name, endpoint_url), fields(region = %region, table_name = %table_name))]
    pub async fn new(
        region: String,
        table_name: String,
        endpoint_url: Option<String>,
    ) -> LockResult<Self> {
        let start_time = std::time::Instant::now();

        let client = crate::ddb_client::connect(&region, endpoint_url).await;
        crate::ddb_client::prepare_table(&client, &table_name)
            .await
            .map_err(|e| LockError::BackendError(format!("DynamoDB setup failed: {e}")))?;

        tracing::info!(
            table = %table_name,
            region = %region,
            backend = "DynamoDB",
            duration_ms = start_time.elapsed().as_millis(),
            "Locks storage initialized"
        );

        Ok(Self { client, table_name })
    }

    /// Create composite partition key from tenant_id, namespace, and lock_key.
    /// Format: "{tenant_id}#{namespace}#{lock_key}", each part percent-encoded so a part containing
    /// `#` can never form another tenant's key.
    fn composite_key(ctx: &RequestContext, lock_key: &str) -> String {
        format!(
            "{}#{}#{}",
            key_segment(ctx.tenant_id()),
            key_segment(ctx.namespace()),
            key_segment(lock_key)
        )
    }

    /// Convert DynamoDB item to Lock.
    fn item_to_lock(item: &HashMap<String, AttributeValue>) -> LockResult<Lock> {
        let text = |name: &str| -> LockResult<&String> {
            item.get(name)
                .and_then(|v| v.as_s().ok())
                .ok_or_else(|| LockError::BackendError(format!("Missing {name}")))
        };
        let number = |name: &str| -> LockResult<i64> {
            item.get(name)
                .and_then(|v| v.as_n().ok())
                .and_then(|n| n.parse().ok())
                .ok_or_else(|| LockError::BackendError(format!("Missing or invalid {name}")))
        };

        // pk is "{tenant_id}#{namespace}#{lock_key}", each segment percent-encoded
        let lock_key = text("pk")?
            .split('#')
            .nth(2)
            .and_then(decode_key_segment)
            .ok_or_else(|| LockError::BackendError("Invalid pk format".to_string()))?;
        let lease_duration_secs = u32::try_from(number("lease_duration_secs")?)
            .map_err(|_| LockError::BackendError("Invalid lease_duration_secs".to_string()))?;

        Ok(Lock {
            lock_key,
            holder_id: text("holder_id")?.clone(),
            version: text("version")?.clone(),
            expires_at: Some(timestamp(number("expires_at")?)),
            lease_duration_secs,
            last_heartbeat: Some(timestamp(number("last_heartbeat")?)),
            metadata: decode_metadata(item.get("metadata").and_then(|v| v.as_s().ok()).map(String::as_str))?,
            locked: number("locked")? != 0,
        })
    }

    /// Convert Lock to DynamoDB item.
    fn lock_to_item(
        ctx: &RequestContext,
        lock: &Lock,
        expires_at_secs: i64,
        last_heartbeat_secs: i64,
    ) -> LockResult<HashMap<String, AttributeValue>> {
        let text = |value: &str| AttributeValue::S(value.to_string());
        let number = |value: i64| AttributeValue::N(value.to_string());
        let mut item = HashMap::from([
            ("pk".to_string(), text(&Self::composite_key(ctx, &lock.lock_key))),
            ("sk".to_string(), text("LOCK")),
            ("holder_id".to_string(), text(&lock.holder_id)),
            ("version".to_string(), text(&lock.version)),
            ("expires_at".to_string(), number(expires_at_secs)),
            ("lease_duration_secs".to_string(), number(i64::from(lock.lease_duration_secs))),
            ("last_heartbeat".to_string(), number(last_heartbeat_secs)),
            ("locked".to_string(), number(i64::from(lock.locked))),
            // DynamoDB removes the item a day after it expires.
            ("ttl".to_string(), number(expires_at_secs + 86400)),
        ]);
        if let Some(json) = encode_metadata(&lock.metadata)? {
            item.insert("metadata".to_string(), AttributeValue::S(json));
        }
        Ok(item)
    }
}

impl DynamoDBLockManager {
    /// The lock item for `lock_key`, read consistently.
    async fn find(&self, ctx: &RequestContext, lock_key: &str) -> LockResult<Option<Lock>> {
        let output = self
            .client
            .get_item()
            .table_name(&self.table_name)
            .key("pk", AttributeValue::S(Self::composite_key(ctx, lock_key)))
            .key("sk", AttributeValue::S("LOCK".to_string()))
            .consistent_read(true)
            .send()
            .await
            .map_err(|e| LockError::BackendError(format!("DynamoDB get_item failed: {e}")))?;
        output.item().map(Self::item_to_lock).transpose()
    }

    /// Why a conditional write on `lock_key` was refused, for holder-gated operations.
    async fn classify_refusal(
        &self,
        ctx: &RequestContext,
        lock_key: &str,
        holder_id: &str,
        on_holder_match: impl FnOnce(Lock) -> LockError,
    ) -> LockError {
        match self.find(ctx, lock_key).await {
            Err(e) => e,
            Ok(None) => LockError::LockNotFound(lock_key.to_string()),
            Ok(Some(lock)) if lock.holder_id != holder_id => {
                LockError::InvalidHolderId(lock.holder_id)
            }
            Ok(Some(lock)) => on_holder_match(lock),
        }
    }
}

#[async_trait]
impl LockManager for DynamoDBLockManager {
    #[instrument(skip(self, ctx, options), fields(lock_key = %options.lock_key, holder_id = %options.holder_id, tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace()))]
    async fn try_acquire_lock(
        &self,
        ctx: &RequestContext,
        options: AcquireLockOptions,
    ) -> LockResult<Lock> {
        require_tenant(ctx)?;
        let now = Utc::now().timestamp();
        let expires_at = now + i64::from(options.lease_duration_secs);
        let lock = Lock {
            lock_key: options.lock_key.clone(),
            holder_id: options.holder_id.clone(),
            version: Ulid::new().to_string(),
            expires_at: Some(timestamp(expires_at)),
            lease_duration_secs: options.lease_duration_secs,
            last_heartbeat: Some(timestamp(now)),
            metadata: options.metadata.clone(),
            locked: true,
        };
        let item = Self::lock_to_item(ctx, &lock, expires_at, now)?;

        // A second pass covers a holder releasing or expiring between the write and the lookup.
        for _ in 0..2 {
            let written = self
                .client
                .put_item()
                .table_name(&self.table_name)
                .set_item(Some(item.clone()))
                .condition_expression(
                    "attribute_not_exists(pk) OR #exp <= :now OR #locked = :unlocked",
                )
                .expression_attribute_names("#exp", "expires_at")
                .expression_attribute_names("#locked", "locked")
                .expression_attribute_values(":now", AttributeValue::N(now.to_string()))
                .expression_attribute_values(":unlocked", AttributeValue::N("0".to_string()))
                .send()
                .await;
            match written {
                Ok(_) => return Ok(lock),
                Err(e) if condition_failed(&e) => {}
                Err(e) => {
                    return Err(LockError::BackendError(format!(
                        "DynamoDB put_item failed: {e}"
                    )))
                }
            }
            if let Some(existing) = self.find(ctx, &options.lock_key).await? {
                let live = existing.locked
                    && existing.expires_at.as_ref().is_some_and(|at| at.seconds > now);
                if live {
                    return if existing.holder_id == options.holder_id {
                        Ok(existing)
                    } else {
                        Err(LockError::LockAlreadyHeld(existing.holder_id))
                    };
                }
            }
        }
        Err(LockError::BackendError(format!(
            "lock '{}' changed concurrently during acquire",
            options.lock_key
        )))
    }

    #[instrument(skip(self, ctx, options), fields(lock_key = %options.lock_key, holder_id = %options.holder_id, version = %options.version, tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace()))]
    async fn renew_lock(
        &self,
        ctx: &RequestContext,
        options: RenewLockOptions,
    ) -> LockResult<Lock> {
        require_tenant(ctx)?;
        let now = Utc::now().timestamp();
        let expires_at = now + i64::from(options.lease_duration_secs);
        let n = |v: i64| AttributeValue::N(v.to_string());
        let mut update = "SET #version = :version, #exp = :exp, #lease = :lease, #hb = :now, #ttl = :ttl"
            .to_string();
        let mut request = self
            .client
            .update_item()
            .table_name(&self.table_name)
            .key("pk", AttributeValue::S(Self::composite_key(ctx, &options.lock_key)))
            .key("sk", AttributeValue::S("LOCK".to_string()))
            .condition_expression("#holder = :holder AND #locked = :one AND #exp > :now")
            .expression_attribute_names("#version", "version")
            .expression_attribute_names("#exp", "expires_at")
            .expression_attribute_names("#lease", "lease_duration_secs")
            .expression_attribute_names("#hb", "last_heartbeat")
            .expression_attribute_names("#ttl", "ttl")
            .expression_attribute_names("#holder", "holder_id")
            .expression_attribute_names("#locked", "locked")
            .expression_attribute_values(":version", AttributeValue::S(Ulid::new().to_string()))
            .expression_attribute_values(":exp", n(expires_at))
            .expression_attribute_values(":lease", n(i64::from(options.lease_duration_secs)))
            .expression_attribute_values(":now", n(now))
            .expression_attribute_values(":ttl", n(expires_at + 86400))
            .expression_attribute_values(":holder", AttributeValue::S(options.holder_id.clone()))
            .expression_attribute_values(":one", n(1))
            .return_values(aws_sdk_dynamodb::types::ReturnValue::AllNew);
        if let Some(json) = encode_metadata(&options.metadata)? {
            update.push_str(", #meta = :meta");
            request = request
                .expression_attribute_names("#meta", "metadata")
                .expression_attribute_values(":meta", AttributeValue::S(json));
        }
        match request.update_expression(update).send().await {
            Ok(output) => match output.attributes() {
                Some(item) => Self::item_to_lock(item),
                None => Err(LockError::BackendError("renew returned no item".to_string())),
            },
            Err(e) if condition_failed(&e) => Err(self
                .classify_refusal(ctx, &options.lock_key, &options.holder_id, |_| {
                    LockError::LockExpired(options.lock_key.clone())
                })
                .await),
            Err(e) => Err(LockError::BackendError(format!(
                "DynamoDB update_item failed: {e}"
            ))),
        }
    }

    #[instrument(skip(self, ctx, options), fields(lock_key = %options.lock_key, holder_id = %options.holder_id, version = %options.version, tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace()))]
    async fn release_lock(
        &self,
        ctx: &RequestContext,
        options: ReleaseLockOptions,
    ) -> LockResult<()> {
        require_tenant(ctx)?;
        let key = AttributeValue::S(Self::composite_key(ctx, &options.lock_key));
        let sort = AttributeValue::S("LOCK".to_string());
        let condition = "#holder = :holder AND #version = :version";
        let holder = AttributeValue::S(options.holder_id.clone());
        let version = AttributeValue::S(options.version.clone());

        let outcome = if options.delete_lock {
            self.client
                .delete_item()
                .table_name(&self.table_name)
                .key("pk", key)
                .key("sk", sort)
                .condition_expression(condition)
                .expression_attribute_names("#holder", "holder_id")
                .expression_attribute_names("#version", "version")
                .expression_attribute_values(":holder", holder)
                .expression_attribute_values(":version", version)
                .send()
                .await
                .map(|_| ())
                .map_err(|e| (condition_failed(&e), e.to_string()))
        } else {
            self.client
                .update_item()
                .table_name(&self.table_name)
                .key("pk", key)
                .key("sk", sort)
                .update_expression("SET #locked = :unlocked")
                .condition_expression(condition)
                .expression_attribute_names("#locked", "locked")
                .expression_attribute_names("#holder", "holder_id")
                .expression_attribute_names("#version", "version")
                .expression_attribute_values(":unlocked", AttributeValue::N("0".to_string()))
                .expression_attribute_values(":holder", holder)
                .expression_attribute_values(":version", version)
                .send()
                .await
                .map(|_| ())
                .map_err(|e| (condition_failed(&e), e.to_string()))
        };
        match outcome {
            Ok(()) => Ok(()),
            Err((true, _)) => Err(self
                .classify_refusal(ctx, &options.lock_key, &options.holder_id, |lock| {
                    LockError::VersionMismatch {
                        expected: lock.version,
                        actual: options.version.clone(),
                    }
                })
                .await),
            Err((false, message)) => Err(LockError::BackendError(format!(
                "DynamoDB release failed: {message}"
            ))),
        }
    }

    #[instrument(skip(self, ctx), fields(lock_key = %lock_key, tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace()))]
    async fn get_lock(&self, ctx: &RequestContext, lock_key: &str) -> LockResult<Option<Lock>> {
        require_tenant(ctx)?;
        self.find(ctx, lock_key).await
    }
}

#[cfg(test)]
mod conformance_tests {
    use super::*;

    /// Needs DynamoDB Local, e.g. `PLEXSPACES_TEST_DYNAMODB_ENDPOINT=http://localhost:8000`.
    #[tokio::test]
    #[ignore = "requires DynamoDB Local: set PLEXSPACES_TEST_DYNAMODB_ENDPOINT"]
    async fn dynamodb_conforms() {
        let endpoint = std::env::var("PLEXSPACES_TEST_DYNAMODB_ENDPOINT")
            .expect("PLEXSPACES_TEST_DYNAMODB_ENDPOINT must be set");
        // DynamoDB Local accepts any credentials.
        static CREDENTIALS: std::sync::Once = std::sync::Once::new();
        CREDENTIALS.call_once(|| {
            std::env::set_var("AWS_ACCESS_KEY_ID", "test");
            std::env::set_var("AWS_SECRET_ACCESS_KEY", "test");
        });
        let manager = DynamoDBLockManager::new(
            "us-east-1".to_string(),
            format!("test-locks-{}", ulid::Ulid::new()),
            Some(endpoint),
        )
        .await
        .unwrap();
        crate::locks::conformance::all(std::sync::Arc::new(manager)).await;
    }
}
