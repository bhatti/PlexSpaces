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

//! DynamoDB key-value store.
//!
//! ## Purpose
//! Implements [`plexspaces_common::KeyValueStore`] on a DynamoDB table so deployments on AWS get
//! a serverless, durable store with no infrastructure to run. It passes the shared conformance
//! suite (`conformance.rs`) like every other backend.
//!
//! ## Table layout
//! ```text
//! pk  (S, hash)   "{tenant}#{namespace}"  each segment percent-encoded
//! sk  (S, range)  "k" + the key (DynamoDB rejects an empty sort key, so the marker lets an
//!                  empty key be stored)
//! v   (B)         the value
//! ttl (N)         optional expiry, epoch seconds (DynamoDB TTL attribute)
//! ```
//! - **Isolation**: the partition key is the only scope, and its segments are percent-encoded
//!   ([`plexspaces_common::key_segment`]), so a tenant or namespace containing `#` can never
//!   address another scope's partition.
//! - **Prefix listing**: one `Query` on the partition with `begins_with(sk, "k" + prefix)`, which is
//!   literal and case-sensitive; pages are followed via `LastEvaluatedKey`.
//! - **Expiry**: DynamoDB deletes expired items lazily (up to days later), so every read treats
//!   an item whose `ttl <= now` as absent. `put` writes a fresh item without `ttl`, clearing it.
//! - **Atomicity**: `cas` and `increment` are single conditional writes. DynamoDB cannot `ADD` to
//!   a binary value, so `increment` reads the 8-byte big-endian counter and conditionally
//!   replaces it, retrying when another writer got there first (each lost race means another
//!   writer made progress, so the retry bound is generous but finite).
//! - **Batches**: `multi_get` uses `BatchGetItem` and `multi_put` uses `BatchWriteItem`
//!   (non-atomic, as the trait allows). Duplicate keys are collapsed first because DynamoDB
//!   rejects them within one batch; for `multi_put` the last pair wins. Unprocessed entries
//!   are resubmitted.
//! - **`cas` and TTL**: a successful `cas` replaces the value and leaves any existing TTL in
//!   place; `cas(None, ..)` over an expired item creates a fresh item.

use crate::ddb_client::{self, condition_failed, TTL_ATTRIBUTE};
use crate::error::{
    counter_overflow, decode_counter, expiry_epoch_secs, require_tenant, storage_error,
};
use async_trait::async_trait;
use aws_sdk_dynamodb::{
    error::DisplayErrorContext,
    primitives::Blob,
    types::{AttributeValue, KeysAndAttributes, PutRequest, WriteRequest},
    Client,
};
use chrono::Utc;
use plexspaces_common::{
    key_segment, KeyValueStore, KeyValueStoreError, KeyValueStoreResult, RequestContext,
    RequestContextExt,
};
use std::collections::HashMap;
use std::time::Duration;
use tracing::info;

type Item = HashMap<String, AttributeValue>;

/// `BatchGetItem` accepts at most 100 keys per request.
const BATCH_GET_LIMIT: usize = 100;
/// `BatchWriteItem` accepts at most 25 writes per request.
const BATCH_WRITE_LIMIT: usize = 25;
/// Resubmissions of unprocessed batch entries before giving up.
const MAX_BATCH_ATTEMPTS: usize = 10;
/// Read-modify-write attempts for `increment` before reporting contention.
const MAX_INCREMENT_ATTEMPTS: usize = 256;

/// Condition: the item is absent or already expired.
const ABSENT_OR_EXPIRED: &str = "attribute_not_exists(pk) OR #ttl <= :now";
/// Condition: the item holds `:expected` and has not expired.
const UNCHANGED_AND_LIVE: &str = "#v = :expected AND (attribute_not_exists(#ttl) OR #ttl > :now)";
/// Filter: the item has no TTL or its TTL is in the future.
const NOT_EXPIRED: &str = "attribute_not_exists(#ttl) OR #ttl > :now";

/// DynamoDB-backed [`KeyValueStore`].
///
/// # Examples
/// ```rust,no_run
/// use plexspaces_common::{KeyValueStore, RequestContext, RequestContextExt};
/// use plexspaces_keyvalue::ddb::DynamoDBKVStore;
///
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let kv = DynamoDBKVStore::new(
///     "us-east-1".to_string(),
///     "plexspaces-kv".to_string(),
///     Some("http://localhost:8000".to_string()), // DynamoDB Local
/// )
/// .await?;
/// let ctx = RequestContext::new_without_auth("tenant".to_string(), "ns".to_string());
/// kv.put(&ctx, "key", b"value".to_vec()).await?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct DynamoDBKVStore {
    client: Client,
    table_name: String,
}

impl DynamoDBKVStore {
    /// Connects to DynamoDB in `region` (or `endpoint_url`, for DynamoDB Local) and creates
    /// `table_name` with its TTL sweep if it does not exist yet.
    ///
    /// Credentials come from the standard AWS provider chain.
    pub async fn new(
        region: String,
        table_name: String,
        endpoint_url: Option<String>,
    ) -> KeyValueStoreResult<Self> {
        let client = ddb_client::connect(&region, endpoint_url).await;
        ddb_client::prepare_table(&client, &table_name)
            .await
            .map_err(storage_error("dynamodb setup"))?;
        info!(table = %table_name, region = %region, backend = "DynamoDB", "KV storage initialized");
        Ok(Self { client, table_name })
    }

    /// The live (unexpired) item for `key`, read consistently.
    async fn fetch(&self, ctx: &RequestContext, key: &str) -> KeyValueStoreResult<Option<Item>> {
        let output = self
            .client
            .get_item()
            .table_name(&self.table_name)
            .key("pk", text(partition(ctx)))
            .key("sk", text(sort_key(key)))
            .consistent_read(true)
            .send()
            .await
            .map_err(sdk_error("dynamodb get_item"))?;
        let now = now_secs();
        Ok(output.item().filter(|item| is_live(item, now)).cloned())
    }

    /// Writes `key` only when it is absent or expired; `false` when a live item is in the way.
    async fn put_if_absent(
        &self,
        ctx: &RequestContext,
        key: &str,
        value: Vec<u8>,
    ) -> KeyValueStoreResult<bool> {
        let written = self
            .client
            .put_item()
            .table_name(&self.table_name)
            .set_item(Some(item(partition(ctx), key, value, None)))
            .condition_expression(ABSENT_OR_EXPIRED)
            .expression_attribute_names("#ttl", TTL_ATTRIBUTE)
            .expression_attribute_values(":now", number(now_secs()))
            .send()
            .await;
        outcome(written, "dynamodb put_item")
    }

    /// Replaces the value of a live `key` only if it still equals `expected`, keeping its TTL.
    async fn replace_if_unchanged(
        &self,
        ctx: &RequestContext,
        key: &str,
        expected: Vec<u8>,
        new_value: Vec<u8>,
    ) -> KeyValueStoreResult<bool> {
        let updated = self
            .client
            .update_item()
            .table_name(&self.table_name)
            .key("pk", text(partition(ctx)))
            .key("sk", text(sort_key(key)))
            .update_expression("SET #v = :new")
            .condition_expression(UNCHANGED_AND_LIVE)
            .expression_attribute_names("#v", "v")
            .expression_attribute_names("#ttl", TTL_ATTRIBUTE)
            .expression_attribute_values(":new", binary(new_value))
            .expression_attribute_values(":expected", binary(expected))
            .expression_attribute_values(":now", number(now_secs()))
            .send()
            .await;
        outcome(updated, "dynamodb update_item")
    }

    /// One read-modify-write attempt; `None` when another writer changed the counter first.
    async fn try_increment(
        &self,
        ctx: &RequestContext,
        key: &str,
        delta: i64,
    ) -> KeyValueStoreResult<Option<i64>> {
        let Some(existing) = self.fetch(ctx, key).await? else {
            let created = self
                .put_if_absent(ctx, key, delta.to_be_bytes().to_vec())
                .await?;
            return Ok(created.then_some(delta));
        };
        let current = decode_counter(&value_of(&existing)?)?;
        let next = current.checked_add(delta).ok_or_else(counter_overflow)?;
        let swapped = self
            .replace_if_unchanged(
                ctx,
                key,
                current.to_be_bytes().to_vec(),
                next.to_be_bytes().to_vec(),
            )
            .await?;
        Ok(swapped.then_some(next))
    }

    /// Live values for up to [`BATCH_GET_LIMIT`] distinct keys, resubmitting unprocessed keys.
    async fn batch_get(
        &self,
        pk: &str,
        keys: &[&str],
    ) -> KeyValueStoreResult<HashMap<String, Vec<u8>>> {
        let wanted = KeysAndAttributes::builder()
            .set_keys(Some(
                keys.iter()
                    .map(|key| {
                        Item::from([
                            ("pk".to_string(), text(pk)),
                            ("sk".to_string(), text(sort_key(key))),
                        ])
                    })
                    .collect(),
            ))
            .consistent_read(true)
            .build()
            .map_err(storage_error("dynamodb batch_get_item"))?;
        let now = now_secs();
        let mut found = HashMap::new();
        let mut pending = wanted;
        for _ in 0..MAX_BATCH_ATTEMPTS {
            let output = self
                .client
                .batch_get_item()
                .request_items(&self.table_name, pending)
                .send()
                .await
                .map_err(sdk_error("dynamodb batch_get_item"))?;
            for item in output
                .responses()
                .and_then(|r| r.get(&self.table_name))
                .into_iter()
                .flatten()
            {
                if is_live(item, now) {
                    found.insert(key_of(item)?, value_of(item)?);
                }
            }
            match output
                .unprocessed_keys()
                .and_then(|u| u.get(&self.table_name))
            {
                Some(rest) if !rest.keys().is_empty() => pending = rest.clone(),
                _ => return Ok(found),
            }
        }
        Err(unprocessed("dynamodb batch_get_item"))
    }

    /// Writes up to [`BATCH_WRITE_LIMIT`] items, resubmitting unprocessed writes.
    async fn batch_write(&self, items: Vec<Item>) -> KeyValueStoreResult<()> {
        let mut pending = items
            .into_iter()
            .map(|item| {
                let put = PutRequest::builder().set_item(Some(item)).build()?;
                Ok(WriteRequest::builder().put_request(put).build())
            })
            .collect::<Result<Vec<_>, aws_sdk_dynamodb::error::BuildError>>()
            .map_err(storage_error("dynamodb batch_write_item"))?;
        for _ in 0..MAX_BATCH_ATTEMPTS {
            let output = self
                .client
                .batch_write_item()
                .request_items(&self.table_name, pending)
                .send()
                .await
                .map_err(sdk_error("dynamodb batch_write_item"))?;
            match output
                .unprocessed_items()
                .and_then(|u| u.get(&self.table_name))
            {
                Some(rest) if !rest.is_empty() => pending = rest.clone(),
                _ => return Ok(()),
            }
        }
        Err(unprocessed("dynamodb batch_write_item"))
    }
}

#[async_trait]
impl KeyValueStore for DynamoDBKVStore {
    async fn get(&self, ctx: &RequestContext, key: &str) -> KeyValueStoreResult<Option<Vec<u8>>> {
        require_tenant(ctx)?;
        self.fetch(ctx, key)
            .await?
            .as_ref()
            .map(value_of)
            .transpose()
    }

    async fn put(
        &self,
        ctx: &RequestContext,
        key: &str,
        value: Vec<u8>,
    ) -> KeyValueStoreResult<()> {
        require_tenant(ctx)?;
        self.write(item(partition(ctx), key, value, None)).await
    }

    async fn put_with_ttl(
        &self,
        ctx: &RequestContext,
        key: &str,
        value: Vec<u8>,
        ttl: Duration,
    ) -> KeyValueStoreResult<()> {
        require_tenant(ctx)?;
        let expires_at = expiry_epoch_secs(ttl);
        self.write(item(partition(ctx), key, value, Some(expires_at)))
            .await
    }

    async fn delete(&self, ctx: &RequestContext, key: &str) -> KeyValueStoreResult<()> {
        require_tenant(ctx)?;
        self.client
            .delete_item()
            .table_name(&self.table_name)
            .key("pk", text(partition(ctx)))
            .key("sk", text(sort_key(key)))
            .send()
            .await
            .map(|_| ())
            .map_err(sdk_error("dynamodb delete_item"))
    }

    async fn exists(&self, ctx: &RequestContext, key: &str) -> KeyValueStoreResult<bool> {
        require_tenant(ctx)?;
        Ok(self.fetch(ctx, key).await?.is_some())
    }

    async fn list_keys(
        &self,
        ctx: &RequestContext,
        prefix: &str,
    ) -> KeyValueStoreResult<Vec<String>> {
        require_tenant(ctx)?;
        let mut query = self
            .client
            .query()
            .table_name(&self.table_name)
            .consistent_read(true)
            .filter_expression(NOT_EXPIRED)
            .projection_expression("sk")
            .expression_attribute_names("#ttl", TTL_ATTRIBUTE)
            .expression_attribute_values(":pk", text(partition(ctx)))
            .expression_attribute_values(":now", number(now_secs()));
        query = query
            .key_condition_expression("pk = :pk AND begins_with(sk, :prefix)")
            .expression_attribute_values(":prefix", text(sort_key(prefix)));
        let mut pages = query.into_paginator().send();
        let mut keys = Vec::new();
        while let Some(page) = pages.next().await {
            for item in page.map_err(sdk_error("dynamodb query"))?.items() {
                keys.push(key_of(item)?);
            }
        }
        Ok(keys)
    }

    async fn cas(
        &self,
        ctx: &RequestContext,
        key: &str,
        expected: Option<Vec<u8>>,
        new_value: Vec<u8>,
    ) -> KeyValueStoreResult<bool> {
        require_tenant(ctx)?;
        match expected {
            None => self.put_if_absent(ctx, key, new_value).await,
            Some(expected) => {
                self.replace_if_unchanged(ctx, key, expected, new_value)
                    .await
            }
        }
    }

    async fn increment(
        &self,
        ctx: &RequestContext,
        key: &str,
        delta: i64,
    ) -> KeyValueStoreResult<i64> {
        require_tenant(ctx)?;
        for _ in 0..MAX_INCREMENT_ATTEMPTS {
            if let Some(total) = self.try_increment(ctx, key, delta).await? {
                return Ok(total);
            }
        }
        Err(KeyValueStoreError::StorageError(format!(
            "increment of '{key}' kept losing races to concurrent writers"
        )))
    }

    async fn get_ttl(
        &self,
        ctx: &RequestContext,
        key: &str,
    ) -> KeyValueStoreResult<Option<Duration>> {
        require_tenant(ctx)?;
        let now = now_secs();
        Ok(self
            .fetch(ctx, key)
            .await?
            .and_then(|item| expires_at(&item))
            .map(|at| Duration::from_secs(u64::try_from(at - now).unwrap_or(0))))
    }

    async fn multi_get(
        &self,
        ctx: &RequestContext,
        keys: &[&str],
    ) -> KeyValueStoreResult<Vec<Option<Vec<u8>>>> {
        require_tenant(ctx)?;
        let mut distinct: Vec<&str> = keys.to_vec();
        distinct.sort_unstable();
        distinct.dedup();
        let pk = partition(ctx);
        let mut found = HashMap::with_capacity(distinct.len());
        for chunk in distinct.chunks(BATCH_GET_LIMIT) {
            found.extend(self.batch_get(&pk, chunk).await?);
        }
        Ok(keys.iter().map(|key| found.get(*key).cloned()).collect())
    }

    async fn multi_put(
        &self,
        ctx: &RequestContext,
        pairs: &[(&str, Vec<u8>)],
    ) -> KeyValueStoreResult<()> {
        require_tenant(ctx)?;
        let pk = partition(ctx);
        // Later pairs win: DynamoDB rejects duplicate keys within one batch.
        let latest: HashMap<&str, &Vec<u8>> = pairs.iter().map(|(k, v)| (*k, v)).collect();
        let items: Vec<Item> = latest
            .into_iter()
            .map(|(key, value)| item(pk.clone(), key, value.clone(), None))
            .collect();
        for chunk in items.chunks(BATCH_WRITE_LIMIT) {
            self.batch_write(chunk.to_vec()).await?;
        }
        Ok(())
    }
}

impl DynamoDBKVStore {
    /// Unconditionally writes a whole item (replacing any previous one, TTL included).
    async fn write(&self, item: Item) -> KeyValueStoreResult<()> {
        self.client
            .put_item()
            .table_name(&self.table_name)
            .set_item(Some(item))
            .send()
            .await
            .map(|_| ())
            .map_err(sdk_error("dynamodb put_item"))
    }
}

/// Partition key for the context's scope: `{tenant}#{namespace}`, each segment percent-encoded
/// so a name containing `#` cannot produce another scope's partition.
fn partition(ctx: &RequestContext) -> String {
    format!(
        "{}#{}",
        key_segment(ctx.tenant_id()),
        key_segment(ctx.namespace())
    )
}

fn now_secs() -> i64 {
    Utc::now().timestamp()
}

fn text(value: impl Into<String>) -> AttributeValue {
    AttributeValue::S(value.into())
}

fn number(value: i64) -> AttributeValue {
    AttributeValue::N(value.to_string())
}

fn binary(value: Vec<u8>) -> AttributeValue {
    AttributeValue::B(Blob::new(value))
}

/// The sort key of `key`: a marker letter first, because DynamoDB rejects an empty sort key.
fn sort_key(key: &str) -> String {
    format!("k{key}")
}

/// The caller's key stored in `item`'s sort key.
fn key_of(item: &Item) -> KeyValueStoreResult<String> {
    string_attribute(item, "sk")?
        .strip_prefix('k')
        .map(str::to_string)
        .ok_or_else(|| {
            KeyValueStoreError::StorageError("dynamodb item has a malformed sort key".into())
        })
}

/// Builds a stored item; without `expires_at` the item never expires.
fn item(pk: String, key: &str, value: Vec<u8>, expires_at: Option<i64>) -> Item {
    let mut item = Item::from([
        ("pk".to_string(), text(pk)),
        ("sk".to_string(), text(sort_key(key))),
        ("v".to_string(), binary(value)),
    ]);
    if let Some(at) = expires_at {
        item.insert(TTL_ATTRIBUTE.to_string(), number(at));
    }
    item
}

fn expires_at(item: &Item) -> Option<i64> {
    item.get(TTL_ATTRIBUTE)?.as_n().ok()?.parse().ok()
}

/// DynamoDB removes expired items lazily, so reads must filter them out themselves.
fn is_live(item: &Item, now: i64) -> bool {
    expires_at(item).is_none_or(|at| at > now)
}

fn value_of(item: &Item) -> KeyValueStoreResult<Vec<u8>> {
    item.get("v")
        .and_then(|v| v.as_b().ok())
        .map(|blob| blob.as_ref().to_vec())
        .ok_or_else(|| KeyValueStoreError::SerializationError("item has no binary value".into()))
}

fn string_attribute(item: &Item, name: &str) -> KeyValueStoreResult<String> {
    item.get(name)
        .and_then(|v| v.as_s().ok())
        .cloned()
        .ok_or_else(|| KeyValueStoreError::SerializationError(format!("item has no '{name}'")))
}

/// Maps an SDK error (whose `Display` is just "service error") to a storage error that includes
/// the full cause chain.
fn sdk_error<E: std::error::Error + 'static>(
    context: &'static str,
) -> impl Fn(E) -> KeyValueStoreError {
    let wrap = storage_error(context);
    move |e| wrap(DisplayErrorContext(e))
}

fn unprocessed(context: &'static str) -> KeyValueStoreError {
    storage_error(context)("DynamoDB kept returning unprocessed entries")
}

/// `true` when a conditional write applied, `false` when its condition failed.
fn outcome<T, E>(
    result: Result<T, aws_sdk_dynamodb::error::SdkError<E>>,
    context: &'static str,
) -> KeyValueStoreResult<bool>
where
    E: aws_sdk_dynamodb::error::ProvideErrorMetadata + std::error::Error + 'static,
{
    match result {
        Ok(_) => Ok(true),
        Err(e) if condition_failed(&e) => Ok(false),
        Err(e) => Err(sdk_error(context)(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(tenant: &str, namespace: &str) -> RequestContext {
        RequestContext::new_without_auth(tenant.to_string(), namespace.to_string())
    }

    #[test]
    fn partitions_do_not_collide_across_hash_characters() {
        let pairs = [("a#b", "c"), ("a", "b#c"), ("a", "b"), ("a%23b", "c")];
        let partitions: std::collections::HashSet<_> =
            pairs.iter().map(|(t, n)| partition(&ctx(t, n))).collect();
        assert_eq!(partitions.len(), pairs.len());
    }

    #[test]
    fn items_without_ttl_never_expire_and_with_ttl_expire_at_the_boundary() {
        let forever = item("p".into(), "k", b"v".to_vec(), None);
        assert!(is_live(&forever, i64::MAX));
        assert_eq!(expires_at(&forever), None);

        let timed = item("p".into(), "k", b"v".to_vec(), Some(100));
        assert!(is_live(&timed, 99));
        assert!(!is_live(&timed, 100), "a ttl equal to now is expired");
        assert_eq!(expires_at(&timed), Some(100));
    }

    #[test]
    fn values_round_trip_and_reject_items_without_one() {
        let stored = item("p".into(), "k", vec![0, 255, 7], None);
        assert_eq!(value_of(&stored).unwrap(), vec![0, 255, 7]);
        assert_eq!(key_of(&stored).unwrap(), "k");
        assert_eq!(string_attribute(&stored, "sk").unwrap(), "kk");
        assert!(matches!(
            value_of(&Item::new()),
            Err(KeyValueStoreError::SerializationError(m)) if m == "item has no binary value"
        ));
        assert!(matches!(
            string_attribute(&Item::new(), "sk"),
            Err(KeyValueStoreError::SerializationError(m)) if m == "item has no 'sk'"
        ));
    }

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
        let store = DynamoDBKVStore::new(
            "us-east-1".to_string(),
            format!("test-kv-{}", ulid::Ulid::new()),
            Some(endpoint),
        )
        .await
        .unwrap();
        crate::conformance::all(std::sync::Arc::new(store)).await;
    }
}
