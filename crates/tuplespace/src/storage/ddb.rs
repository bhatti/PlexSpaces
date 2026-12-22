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

//! DynamoDB tuple storage, scoped by tenant and namespace.
//!
//! ## Purpose
//! Serverless, durable tuple storage. Every item belongs to one tenant and namespace through
//! its partition key, so spaces sharing a table never see each other's tuples.
//!
//! ## Table Schema
//! ```text
//! Partition Key: pk = "{tenant}#{namespace}"      (each part percent-encoded)
//! Sort Key:      sk = "T#{created_micros}#{id}"   (a Query lists a scope oldest first)
//! Attributes:
//!   - tuple_id: String
//!   - tuple_json: String (serialized Tuple)
//!   - created_at / expires_at: Number (UNIX milliseconds; expires_at only with a lease)
//!   - renewable: Bool
//!   - ttl: Number (UNIX seconds; DynamoDB TTL removes expired items eventually)
//! ```
//!
//! ## Behavior
//! - **Take** claims each tuple with a conditional `DeleteItem`; only the caller whose delete
//!   finds the item gets the tuple.
//! - **Read/Take** query the scope's partition (paginated, consistent) and match patterns
//!   client-side. Expired items are ignored even before DynamoDB TTL deletes them.
//! - **Blocking** operations poll with exponential backoff.

use super::{poll_for_tuples, TupleSpaceStorage};
use crate::{Pattern, Tuple, TupleSpaceError};
use async_trait::async_trait;
use aws_sdk_dynamodb::{
    error::ProvideErrorMetadata,
    types::{
        AttributeDefinition, AttributeValue, BillingMode, DeleteRequest, KeySchemaElement, KeyType,
        ReturnValue, ScalarAttributeType, TimeToLiveSpecification, WriteRequest,
    },
    Client as DynamoDbClient,
};
use chrono::{DateTime, Utc};
use plexspaces_common::key_segment;
use plexspaces_proto::tuplespace::v1::StorageStats;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, error, instrument, warn};

/// DynamoDB allows at most 25 requests per `BatchWriteItem`.
const BATCH_LIMIT: usize = 25;

/// Operation counters (lock-free).
#[derive(Debug, Default)]
struct DdbOperationStats {
    total_operations: AtomicU64,
    read_operations: AtomicU64,
    write_operations: AtomicU64,
    take_operations: AtomicU64,
    total_latency_us: AtomicU64,
}

/// A live tuple read from DynamoDB.
struct Entry {
    sk: String,
    id: String,
    tuple: Tuple,
    renewable: bool,
}

/// DynamoDB tuple storage for one tenant and namespace.
///
/// Create a root with [`DynamoDBStorage::new`], then call [`TupleSpaceStorage::scoped`] for each
/// tenant and namespace. Scoped views share the client and table.
#[derive(Clone)]
pub struct DynamoDBStorage {
    client: DynamoDbClient,
    table_name: String,
    /// Partition key value for this scope.
    pk: String,
    stats: Arc<DdbOperationStats>,
}

fn partition_key(tenant: &str, namespace: &str) -> String {
    format!("{}#{}", key_segment(tenant), key_segment(namespace))
}

fn s(value: impl Into<String>) -> AttributeValue {
    AttributeValue::S(value.into())
}

fn n(value: i64) -> AttributeValue {
    AttributeValue::N(value.to_string())
}

fn backend_err(context: &'static str) -> impl Fn(String) -> TupleSpaceError {
    move |e| TupleSpaceError::BackendError(format!("{context}: {e}"))
}

impl DynamoDBStorage {
    /// Connects to DynamoDB and creates the table (with TTL enabled) if it does not exist.
    ///
    /// ## Arguments
    /// * `region` - AWS region (e.g., "us-east-1")
    /// * `table_name` - DynamoDB table name
    /// * `endpoint_url` - Optional endpoint URL (for DynamoDB Local testing)
    #[instrument(skip(region, table_name, endpoint_url), fields(region = %region, table_name = %table_name))]
    pub async fn new(
        region: String,
        table_name: String,
        endpoint_url: Option<String>,
    ) -> Result<Self, TupleSpaceError> {
        let mut config_builder = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region(aws_config::Region::new(region));
        if let Some(endpoint) = endpoint_url {
            config_builder = config_builder.endpoint_url(endpoint);
        }
        let client = DynamoDbClient::new(&config_builder.load().await);

        Self::ensure_table_exists(&client, &table_name).await?;
        Self::enable_ttl(&client, &table_name).await?;

        Ok(Self {
            client,
            table_name,
            pk: partition_key("", ""),
            stats: Arc::new(DdbOperationStats::default()),
        })
    }

    /// Creates the table if it does not exist, then waits until it is active.
    #[instrument(skip(client), fields(table_name = %table_name))]
    async fn ensure_table_exists(
        client: &DynamoDbClient,
        table_name: &str,
    ) -> Result<(), TupleSpaceError> {
        if !Self::table_exists(client, table_name).await? {
            debug!(table_name = %table_name, "Creating DynamoDB tuples table");
            match Self::create_table(client, table_name).await {
                Ok(()) => {}
                // Another node created it between our check and our create.
                Err(e) if e.contains("ResourceInUseException") => {}
                Err(e) => {
                    return Err(TupleSpaceError::BackendError(format!(
                        "Failed to create DynamoDB table: {e}"
                    )))
                }
            }
        }
        Self::wait_for_table_active(client, table_name).await
    }

    async fn table_exists(
        client: &DynamoDbClient,
        table_name: &str,
    ) -> Result<bool, TupleSpaceError> {
        match client.describe_table().table_name(table_name).send().await {
            Ok(_) => Ok(true),
            Err(e) if e.code() == Some("ResourceNotFoundException") => Ok(false),
            Err(e) => {
                error!(error = %e, "DynamoDB describe_table failed");
                Err(TupleSpaceError::BackendError(format!(
                    "Failed to check table existence: {e}"
                )))
            }
        }
    }

    /// Table keyed by `pk` (scope) and `sk` (creation time and id).
    async fn create_table(client: &DynamoDbClient, table_name: &str) -> Result<(), String> {
        let key = |name: &str, key_type: KeyType| {
            KeySchemaElement::builder()
                .attribute_name(name)
                .key_type(key_type)
                .build()
                .map_err(|e| format!("Failed to build key schema: {e}"))
        };
        let attribute = |name: &str| {
            AttributeDefinition::builder()
                .attribute_name(name)
                .attribute_type(ScalarAttributeType::S)
                .build()
                .map_err(|e| format!("Failed to build attribute definition: {e}"))
        };
        client
            .create_table()
            .table_name(table_name)
            .billing_mode(BillingMode::PayPerRequest)
            .key_schema(key("pk", KeyType::Hash)?)
            .key_schema(key("sk", KeyType::Range)?)
            .attribute_definitions(attribute("pk")?)
            .attribute_definitions(attribute("sk")?)
            .send()
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// Enable TTL on the table.
    #[instrument(skip(client), fields(table_name = %table_name))]
    async fn enable_ttl(client: &DynamoDbClient, table_name: &str) -> Result<(), TupleSpaceError> {
        let ttl_spec = TimeToLiveSpecification::builder()
            .enabled(true)
            .attribute_name("ttl")
            .build()
            .map_err(|e| {
                TupleSpaceError::BackendError(format!("Failed to build TTL spec: {}", e))
            })?;

        match client
            .update_time_to_live()
            .table_name(table_name)
            .time_to_live_specification(ttl_spec)
            .send()
            .await
        {
            Ok(_) => {
                debug!(table_name = %table_name, "TTL enabled");
                Ok(())
            }
            Err(e) => {
                let error_str = e.to_string();
                if error_str.contains("TimeToLiveAlreadyEnabled") {
                    debug!(table_name = %table_name, "TTL already enabled");
                    Ok(())
                } else {
                    warn!(error = %e, table_name = %table_name, "Failed to enable TTL (non-critical)");
                    Ok(())
                }
            }
        }
    }

    /// Wait for table to become active.
    #[instrument(skip(client), fields(table_name = %table_name))]
    async fn wait_for_table_active(
        client: &DynamoDbClient,
        table_name: &str,
    ) -> Result<(), TupleSpaceError> {
        use aws_sdk_dynamodb::types::TableStatus;

        let mut attempts = 0;
        let max_attempts = 30;

        loop {
            let describe_result = client
                .describe_table()
                .table_name(table_name)
                .send()
                .await
                .map_err(|e| {
                    TupleSpaceError::BackendError(format!("Failed to describe table: {}", e))
                })?;

            if let Some(status) = describe_result.table().and_then(|t| t.table_status()) {
                match status {
                    TableStatus::Active => {
                        debug!(table_name = %table_name, "Table is now active");
                        return Ok(());
                    }
                    TableStatus::Creating => {
                        attempts += 1;
                        if attempts >= max_attempts {
                            return Err(TupleSpaceError::BackendError(format!(
                                "Table creation timeout after {} attempts",
                                max_attempts
                            )));
                        }
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                    _ => {
                        return Err(TupleSpaceError::BackendError(format!(
                            "Table in unexpected status: {:?}",
                            status
                        )));
                    }
                }
            } else {
                return Err(TupleSpaceError::BackendError(
                    "Table status not available".to_string(),
                ));
            }
        }
    }

    fn record_operation(&self, op: &str, started: std::time::Instant) {
        self.stats.total_operations.fetch_add(1, Relaxed);
        self.stats
            .total_latency_us
            .fetch_add(started.elapsed().as_micros() as u64, Relaxed);
        match op {
            "read" => &self.stats.read_operations,
            "write" => &self.stats.write_operations,
            _ => &self.stats.take_operations,
        }
        .fetch_add(1, Relaxed);
    }

    /// Item for `tuple`, plus its sort key and generated id.
    fn new_item(
        &self,
        tuple: &Tuple,
    ) -> Result<(String, HashMap<String, AttributeValue>), TupleSpaceError> {
        let id = ulid::Ulid::new().to_string();
        let created = Utc::now();
        let sk = format!("T#{:020}#{id}", created.timestamp_micros());
        let tuple_json = serde_json::to_string(tuple).map_err(|e| {
            TupleSpaceError::SerializationError(format!("Serialization failed: {e}"))
        })?;

        let mut item = HashMap::new();
        item.insert("pk".to_string(), s(&self.pk));
        item.insert("sk".to_string(), s(sk));
        item.insert("tuple_id".to_string(), s(&id));
        item.insert("tuple_json".to_string(), s(tuple_json));
        item.insert("created_at".to_string(), n(created.timestamp_millis()));
        let lease = tuple.lease();
        item.insert(
            "renewable".to_string(),
            AttributeValue::Bool(lease.is_some_and(|l| l.is_renewable())),
        );
        if let Some(lease) = lease {
            item.insert(
                "expires_at".to_string(),
                n(lease.expires_at().timestamp_millis()),
            );
            item.insert("ttl".to_string(), n(lease.expires_at().timestamp()));
        }
        Ok((id, item))
    }

    fn entry_from_item(
        item: &HashMap<String, AttributeValue>,
    ) -> Result<(Entry, Option<i64>), TupleSpaceError> {
        let text = |name: &str| -> Result<&String, TupleSpaceError> {
            match item.get(name) {
                Some(AttributeValue::S(v)) => Ok(v),
                _ => Err(TupleSpaceError::BackendError(format!(
                    "Item missing {name}"
                ))),
            }
        };
        let tuple: Tuple = serde_json::from_str(text("tuple_json")?).map_err(|e| {
            TupleSpaceError::SerializationError(format!("Deserialization failed: {e}"))
        })?;
        let expires_ms = match item.get("expires_at") {
            Some(AttributeValue::N(v)) => v.parse::<i64>().ok(),
            _ => None,
        };
        let renewable = matches!(item.get("renewable"), Some(AttributeValue::Bool(true)));
        Ok((
            Entry {
                sk: text("sk")?.clone(),
                id: text("tuple_id")?.clone(),
                tuple,
                renewable,
            },
            expires_ms,
        ))
    }

    /// Live tuples of this scope, oldest first.
    async fn live_entries(&self) -> Result<Vec<Entry>, TupleSpaceError> {
        let now_ms = Utc::now().timestamp_millis();
        let mut live = Vec::new();
        let mut start_key = None;
        loop {
            let page = self
                .client
                .query()
                .table_name(&self.table_name)
                .key_condition_expression("pk = :pk")
                .expression_attribute_values(":pk", s(&self.pk))
                .consistent_read(true)
                .set_exclusive_start_key(start_key.take())
                .send()
                .await
                .map_err(|e| backend_err("Query failed")(e.to_string()))?;
            for item in page.items() {
                let (entry, expires_ms) = Self::entry_from_item(item)?;
                if expires_ms.map_or(true, |at| at > now_ms) {
                    live.push(entry);
                }
            }
            match page.last_evaluated_key() {
                Some(key) if !key.is_empty() => start_key = Some(key.clone()),
                _ => return Ok(live),
            }
        }
    }

    async fn read_now(&self, pattern: &Pattern) -> Result<Vec<Tuple>, TupleSpaceError> {
        Ok(self
            .live_entries()
            .await?
            .into_iter()
            .filter(|e| e.tuple.matches(pattern))
            .map(|e| e.tuple)
            .collect())
    }

    /// Deletes `sk`; true only for the caller whose delete found the item.
    async fn delete_if_present(&self, sk: &str) -> Result<bool, TupleSpaceError> {
        let result = self
            .client
            .delete_item()
            .table_name(&self.table_name)
            .key("pk", s(&self.pk))
            .key("sk", s(sk))
            .condition_expression("attribute_exists(pk)")
            .return_values(ReturnValue::AllOld)
            .send()
            .await;
        match result {
            Ok(_) => Ok(true),
            Err(e)
                if e.as_service_error()
                    .is_some_and(|se| se.is_conditional_check_failed_exception()) =>
            {
                Ok(false)
            }
            Err(e) => Err(backend_err("DeleteItem failed")(e.to_string())),
        }
    }

    /// Removes up to `limit` matching tuples, each claimed by its own conditional delete.
    async fn claim(&self, pattern: &Pattern, limit: usize) -> Result<Vec<Tuple>, TupleSpaceError> {
        let mut claimed = Vec::new();
        for entry in self.live_entries().await? {
            if claimed.len() >= limit {
                break;
            }
            if entry.tuple.matches(pattern) && self.delete_if_present(&entry.sk).await? {
                claimed.push(entry.tuple);
            }
        }
        Ok(claimed)
    }

    /// Applies `requests` in `BatchWriteItem` calls, retrying unprocessed items.
    async fn batch_write(&self, requests: Vec<WriteRequest>) -> Result<(), TupleSpaceError> {
        for chunk in requests.chunks(BATCH_LIMIT) {
            let mut pending = chunk.to_vec();
            while !pending.is_empty() {
                let output = self
                    .client
                    .batch_write_item()
                    .request_items(&self.table_name, pending)
                    .send()
                    .await
                    .map_err(|e| backend_err("BatchWriteItem failed")(e.to_string()))?;
                pending = output
                    .unprocessed_items()
                    .and_then(|m| m.get(&self.table_name))
                    .cloned()
                    .unwrap_or_default();
            }
        }
        Ok(())
    }
}

#[async_trait]
impl TupleSpaceStorage for DynamoDBStorage {
    fn scoped(&self, tenant: &str, namespace: &str) -> Arc<dyn TupleSpaceStorage> {
        Arc::new(Self {
            pk: partition_key(tenant, namespace),
            stats: Arc::new(DdbOperationStats::default()),
            ..self.clone()
        })
    }

    async fn write(&self, tuple: Tuple) -> Result<String, TupleSpaceError> {
        let started = std::time::Instant::now();
        let (id, item) = self.new_item(&tuple)?;
        self.client
            .put_item()
            .table_name(&self.table_name)
            .set_item(Some(item))
            .send()
            .await
            .map_err(|e| backend_err("PutItem failed")(e.to_string()))?;
        self.record_operation("write", started);
        Ok(id)
    }

    async fn write_batch(&self, tuples: Vec<Tuple>) -> Result<Vec<String>, TupleSpaceError> {
        let mut ids = Vec::with_capacity(tuples.len());
        let mut requests = Vec::with_capacity(tuples.len());
        for tuple in &tuples {
            let (id, item) = self.new_item(tuple)?;
            ids.push(id);
            requests.push(
                WriteRequest::builder()
                    .put_request(
                        aws_sdk_dynamodb::types::PutRequest::builder()
                            .set_item(Some(item))
                            .build()
                            .map_err(|e| backend_err("PutRequest")(e.to_string()))?,
                    )
                    .build(),
            );
        }
        self.batch_write(requests).await?;
        Ok(ids)
    }

    async fn read(
        &self,
        pattern: Pattern,
        timeout: Option<Duration>,
    ) -> Result<Vec<Tuple>, TupleSpaceError> {
        let started = std::time::Instant::now();
        let found = match timeout {
            None => self.read_now(&pattern).await?,
            Some(t) => poll_for_tuples(t, || self.read_now(&pattern)).await?,
        };
        self.record_operation("read", started);
        Ok(found)
    }

    async fn take(
        &self,
        pattern: Pattern,
        limit: usize,
        timeout: Option<Duration>,
    ) -> Result<Vec<Tuple>, TupleSpaceError> {
        let started = std::time::Instant::now();
        let taken = match timeout {
            None => self.claim(&pattern, limit).await?,
            Some(t) => poll_for_tuples(t, || self.claim(&pattern, limit)).await?,
        };
        self.record_operation("take", started);
        Ok(taken)
    }

    async fn count(&self, pattern: Pattern) -> Result<usize, TupleSpaceError> {
        Ok(self.read_now(&pattern).await?.len())
    }

    async fn exists(&self, pattern: Pattern) -> Result<bool, TupleSpaceError> {
        Ok(!self.read_now(&pattern).await?.is_empty())
    }

    async fn renew_lease(
        &self,
        tuple_id: &str,
        new_ttl: Option<Duration>,
    ) -> Result<DateTime<Utc>, TupleSpaceError> {
        let entry = self
            .live_entries()
            .await?
            .into_iter()
            .find(|e| e.id == tuple_id)
            .ok_or(TupleSpaceError::NotFound)?;
        if !entry.renewable {
            return Err(TupleSpaceError::LeaseError(
                "Lease is not renewable".to_string(),
            ));
        }
        let extension = match (new_ttl, entry.tuple.lease()) {
            (Some(ttl), _) => chrono::Duration::milliseconds(ttl.as_millis() as i64),
            (None, Some(lease)) => chrono::Duration::seconds(lease.ttl_seconds() as i64),
            (None, None) => {
                return Err(TupleSpaceError::LeaseError(
                    "No lease associated with tuple".to_string(),
                ))
            }
        };
        let new_expiry = Utc::now() + extension;
        self.client
            .update_item()
            .table_name(&self.table_name)
            .key("pk", s(&self.pk))
            .key("sk", s(&entry.sk))
            .update_expression("SET expires_at = :ms, #t = :secs")
            .condition_expression("attribute_exists(pk)")
            .expression_attribute_names("#t", "ttl")
            .expression_attribute_values(":ms", n(new_expiry.timestamp_millis()))
            .expression_attribute_values(":secs", n(new_expiry.timestamp()))
            .send()
            .await
            .map_err(|e| backend_err("UpdateItem failed")(e.to_string()))?;
        Ok(new_expiry)
    }

    async fn clear(&self) -> Result<(), TupleSpaceError> {
        let mut requests = Vec::new();
        let mut start_key = None;
        loop {
            let page = self
                .client
                .query()
                .table_name(&self.table_name)
                .key_condition_expression("pk = :pk")
                .expression_attribute_values(":pk", s(&self.pk))
                .projection_expression("pk, sk")
                .consistent_read(true)
                .set_exclusive_start_key(start_key.take())
                .send()
                .await
                .map_err(|e| backend_err("Query failed")(e.to_string()))?;
            for item in page.items() {
                let key: HashMap<_, _> = ["pk", "sk"]
                    .into_iter()
                    .filter_map(|k| item.get(k).map(|v| (k.to_string(), v.clone())))
                    .collect();
                requests.push(
                    WriteRequest::builder()
                        .delete_request(
                            DeleteRequest::builder()
                                .set_key(Some(key))
                                .build()
                                .map_err(|e| backend_err("DeleteRequest")(e.to_string()))?,
                        )
                        .build(),
                );
            }
            match page.last_evaluated_key() {
                Some(key) if !key.is_empty() => start_key = Some(key.clone()),
                _ => break,
            }
        }
        self.batch_write(requests).await
    }

    async fn stats(&self) -> Result<StorageStats, TupleSpaceError> {
        let tuple_count = self.live_entries().await?.len() as u64;
        let total_ops = self.stats.total_operations.load(Relaxed);
        let avg_latency_ms = if total_ops > 0 {
            ((self.stats.total_latency_us.load(Relaxed) as f64 / total_ops as f64) / 1000.0) as f32
        } else {
            0.0
        };
        Ok(StorageStats {
            tuple_count,
            memory_bytes: 0,
            total_operations: total_ops,
            read_operations: self.stats.read_operations.load(Relaxed),
            write_operations: self.stats.write_operations.load(Relaxed),
            take_operations: self.stats.take_operations.load(Relaxed),
            avg_latency_ms,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::conformance;
    use super::*;
    use crate::{Lease, PatternField, TupleField};

    #[test]
    fn partition_keys_cannot_address_other_scopes() {
        assert_ne!(partition_key("a#b", "c"), partition_key("a", "b#c"));
        assert_eq!(partition_key("a#b", "c"), "a%23b#c");
    }

    /// DynamoDB tests need a server, e.g. DynamoDB Local:
    /// `PLEXSPACES_TEST_DYNAMODB_ENDPOINT=http://localhost:8000 cargo test -- --ignored`.
    async fn ddb_root() -> Arc<dyn TupleSpaceStorage> {
        let endpoint = std::env::var("PLEXSPACES_TEST_DYNAMODB_ENDPOINT")
            .expect("PLEXSPACES_TEST_DYNAMODB_ENDPOINT must be set");
        // DynamoDB Local accepts any credentials; set them once for all tests in the process.
        static CREDENTIALS: std::sync::Once = std::sync::Once::new();
        CREDENTIALS.call_once(|| {
            std::env::set_var("AWS_ACCESS_KEY_ID", "test");
            std::env::set_var("AWS_SECRET_ACCESS_KEY", "test");
        });
        Arc::new(
            DynamoDBStorage::new(
                "us-east-1".to_string(),
                format!("test-tuples-{}", ulid::Ulid::new()),
                Some(endpoint),
            )
            .await
            .unwrap(),
        )
    }

    fn wildcard() -> Pattern {
        Pattern::new(vec![PatternField::Wildcard])
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local: set PLEXSPACES_TEST_DYNAMODB_ENDPOINT"]
    async fn dynamodb_conforms() {
        let root = ddb_root().await;
        conformance::scopes_are_isolated(Arc::clone(&root)).await;
        conformance::clear_is_scoped(Arc::clone(&root)).await;
        conformance::take_honors_limit(Arc::clone(&root)).await;
        conformance::concurrent_takers_claim_distinct_tuples(Arc::clone(&root)).await;
        conformance::basic_operations(Arc::clone(&root)).await;
        conformance::blocking_take_waits_for_a_tuple(root).await;
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local: set PLEXSPACES_TEST_DYNAMODB_ENDPOINT"]
    async fn dynamodb_expired_tuples_disappear_and_leases_renew() {
        let space = ddb_root().await.scoped("t", "n");
        space
            .write(
                Tuple::new(vec![TupleField::Integer(1)])
                    .with_lease(Lease::new(chrono::Duration::milliseconds(-1))),
            )
            .await
            .unwrap();
        assert_eq!(space.count(wildcard()).await.unwrap(), 0);

        let id = space
            .write(
                Tuple::new(vec![TupleField::Integer(2)])
                    .with_lease(Lease::new(chrono::Duration::seconds(60)).renewable()),
            )
            .await
            .unwrap();
        let renewed = space
            .renew_lease(&id, Some(Duration::from_secs(3600)))
            .await
            .unwrap();
        assert!(renewed > Utc::now() + chrono::Duration::seconds(3000));
        assert!(matches!(
            space.renew_lease("missing", None).await,
            Err(TupleSpaceError::NotFound)
        ));
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local: set PLEXSPACES_TEST_DYNAMODB_ENDPOINT"]
    async fn dynamodb_lists_every_tuple_beyond_one_page() {
        let space = ddb_root().await.scoped("t", "n");
        let tuples: Vec<_> = (0..300)
            .map(|i| {
                Tuple::new(vec![
                    TupleField::Integer(i),
                    TupleField::String("x".repeat(4000)),
                ])
            })
            .collect();
        space.write_batch(tuples).await.unwrap();

        let any_two = Pattern::new(vec![PatternField::Wildcard, PatternField::Wildcard]);
        assert_eq!(space.count(any_two).await.unwrap(), 300);
    }
}
