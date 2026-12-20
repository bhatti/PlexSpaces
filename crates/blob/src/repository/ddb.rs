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

//! DynamoDB-based BlobRepository implementation.
//!
//! ## Purpose
//! Provides a DynamoDB backend for blob metadata storage with the same semantics as the SQL
//! repository: every operation is scoped to exactly one `(tenant_id, namespace)` and listings
//! are ordered newest first with exact totals.
//!
//! ## Table Schema
//! ```text
//! Partition Key: pk = "{tenant}#{namespace}#{blob_id}"   (each segment encoded with key_segment)
//! Sort Key:      sk = "METADATA"
//! Attributes:    blob_id, tenant_id, namespace, name, sha256, content_type, content_length,
//!                etag, blob_group, kind, metadata_json, tags_json, expires_at (epoch seconds),
//!                created_at_ms, updated_at_ms (epoch milliseconds), tenant_namespace,
//!                expiry_shard (only when the blob expires)
//! GSI name_index:   tenant_namespace = "{tenant}#{namespace}" (hash), name (range)
//! GSI expiry_index: expiry_shard (hash), expires_at (range); sparse, expiring blobs only
//! ```
//! Segments are encoded with [`plexspaces_common::key_segment`], so `#` inside a tenant or
//! namespace can never make two scopes share a key.
//!
//! ## Names
//! A blob name is unique within its scope, but DynamoDB cannot enforce that on a GSI. `save`
//! writes the new item, queries `name_index` for the name and deletes every blob except the
//! newest. Two uploads of one name that run concurrently may both miss each other (the GSI is
//! eventually consistent); both blobs then stay live until the next upload of that name, which
//! removes all but the newest. Meanwhile every read picks the newest, so the outcome never
//! depends on timing: "newest" is the greatest `(created_at_ms, blob_id)` pair, exact to the
//! millisecond with the ULID `blob_id` breaking ties.
//!
//! ## Expiry
//! `get` and `list` treat a blob at or past `expires_at` as absent. `list_expired` queries every
//! shard of `expiry_index` for rows due at `now` and merges them oldest first; the shard is a
//! stable hash of the `blob_id` so no single partition takes every expiring write. Expiry is in
//! whole seconds, the DynamoDB number granularity used for `expires_at`.
//!
//! ## Listing
//! A listing queries `name_index` for the scope (narrowed by an exact name or name prefix when
//! given), applies the remaining filters in memory, orders by `created_at` descending and then
//! slices the requested window. The whole scope is read per call; DynamoDB cannot order or count
//! a filtered GSI result any other way.

use super::ddb_schema;
use super::{validate_page, BlobRepository, ListFilters};
use crate::{BlobError, BlobResult};
use async_trait::async_trait;
use aws_sdk_dynamodb::{
    error::DisplayErrorContext, types::AttributeValue, Client as DynamoDbClient,
};
use chrono::{DateTime, Utc};
use plexspaces_common::{key_segment, RequestContext, RequestContextExt};
use plexspaces_proto::storage::v1::BlobMetadata;
use prost_types::Timestamp;
use std::collections::HashMap;
use tracing::{error, instrument, warn};

type Item = HashMap<String, AttributeValue>;

const SORT_KEY: &str = "METADATA";

/// DynamoDB BlobRepository implementation.
#[derive(Clone)]
pub struct DynamoDBBlobRepository {
    client: DynamoDbClient,
    table_name: String,
}

impl DynamoDBBlobRepository {
    /// Create a new DynamoDB BlobRepository, creating the table if it does not exist.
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
    ) -> BlobResult<Self> {
        let start = std::time::Instant::now();
        let mut config_builder = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region(aws_config::Region::new(region.clone()));
        if let Some(endpoint) = endpoint_url {
            config_builder = config_builder.endpoint_url(endpoint);
        }
        let client = DynamoDbClient::new(&config_builder.load().await);
        ddb_schema::ensure_table_exists(&client, &table_name).await?;

        tracing::info!(
            table = %table_name,
            region = %region,
            duration_ms = start.elapsed().as_millis(),
            "Blob metadata repository initialized"
        );
        Ok(Self { client, table_name })
    }

    /// Key of the `(tenant, namespace)` scope: the GSI hash key and the prefix of every `pk`.
    fn scope_key(ctx: &RequestContext) -> String {
        format!(
            "{}#{}",
            key_segment(ctx.tenant_id()),
            key_segment(ctx.namespace())
        )
    }

    fn primary_key(ctx: &RequestContext, blob_id: &str) -> String {
        format!("{}#{}", Self::scope_key(ctx), key_segment(blob_id))
    }
}

/// Records duration and outcome of one repository operation.
fn observe<T>(op: &'static str, start: std::time::Instant, result: &BlobResult<T>) {
    metrics::histogram!("plexspaces_blob_ddb_duration_seconds", "op" => op)
        .record(start.elapsed().as_secs_f64());
    let outcome = if result.is_ok() { "success" } else { "error" };
    metrics::counter!("plexspaces_blob_ddb_requests_total", "op" => op, "result" => outcome)
        .increment(1);
}

/// Maps a DynamoDB SDK failure of operation `op` to a [`BlobError`], logging it once.
fn storage_error<E: std::error::Error + 'static>(op: &'static str) -> impl FnOnce(E) -> BlobError {
    move |e| {
        let message = format!("DynamoDB {op} failed: {}", DisplayErrorContext(&e));
        error!(error = %message, "Blob metadata repository error");
        BlobError::StorageError(message)
    }
}

fn attr_s(item: &Item, name: &str) -> Option<String> {
    item.get(name).and_then(|v| v.as_s().ok()).cloned()
}

fn attr_n(item: &Item, name: &str) -> Option<i64> {
    item.get(name)
        .and_then(|v| v.as_n().ok())
        .and_then(|n| n.parse().ok())
}

fn attr_json_map(item: &Item, name: &str) -> HashMap<String, String> {
    attr_s(item, name)
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default()
}

fn timestamp(seconds: i64) -> Timestamp {
    Timestamp { seconds, nanos: 0 }
}

/// Epoch milliseconds of `ts`; sub-millisecond precision is dropped.
fn timestamp_to_millis(ts: &Timestamp) -> i64 {
    ts.seconds
        .saturating_mul(1000)
        .saturating_add(i64::from(ts.nanos / 1_000_000))
}

fn timestamp_from_millis(millis: i64) -> Timestamp {
    Timestamp {
        seconds: millis.div_euclid(1000),
        nanos: millis.rem_euclid(1000) as i32 * 1_000_000,
    }
}

fn item_to_metadata(item: &Item) -> BlobResult<BlobMetadata> {
    let required = |name: &str| {
        attr_s(item, name).ok_or_else(|| BlobError::StorageError(format!("Missing {name}")))
    };
    let now = Utc::now().timestamp_millis();
    Ok(BlobMetadata {
        blob_id: required("blob_id")?,
        tenant_id: required("tenant_id")?,
        namespace: required("namespace")?,
        name: required("name")?,
        sha256: required("sha256")?,
        content_type: attr_s(item, "content_type").unwrap_or_default(),
        content_length: attr_n(item, "content_length").unwrap_or(0),
        etag: attr_s(item, "etag").unwrap_or_default(),
        blob_group: attr_s(item, "blob_group").unwrap_or_default(),
        kind: attr_s(item, "kind").unwrap_or_default(),
        metadata: attr_json_map(item, "metadata_json"),
        tags: attr_json_map(item, "tags_json"),
        expires_at: attr_n(item, "expires_at").map(timestamp),
        created_at: Some(timestamp_from_millis(
            attr_n(item, "created_at_ms").unwrap_or(now),
        )),
        updated_at: Some(timestamp_from_millis(
            attr_n(item, "updated_at_ms").unwrap_or(now),
        )),
    })
}

/// The `expiry_index` partition of `blob_id`: FNV-1a, which (unlike `DefaultHasher`) is stable
/// across Rust versions, so a row is always written to and queried from the same shard.
fn expiry_shard(blob_id: &str) -> String {
    let hash = blob_id
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    (hash % u64::from(ddb_schema::EXPIRY_SHARDS)).to_string()
}

/// True when `metadata` has no expiry or it lies after `now_secs`.
fn is_live(metadata: &BlobMetadata, now_secs: i64) -> bool {
    metadata.expires_at.as_ref().map_or(true, |at| at.seconds > now_secs)
}

fn metadata_to_item(ctx: &RequestContext, metadata: &BlobMetadata) -> BlobResult<Item> {
    let now = Utc::now().timestamp_millis();
    let created_at = metadata.created_at.as_ref().map_or(now, timestamp_to_millis);
    let updated_at = metadata.updated_at.as_ref().map_or(now, timestamp_to_millis);
    let s = |value: &str| AttributeValue::S(value.to_string());
    let n = |value: i64| AttributeValue::N(value.to_string());

    let mut item = Item::from([
        (
            "pk".to_string(),
            AttributeValue::S(DynamoDBBlobRepository::primary_key(ctx, &metadata.blob_id)),
        ),
        ("sk".to_string(), s(SORT_KEY)),
        (
            "tenant_namespace".to_string(),
            AttributeValue::S(DynamoDBBlobRepository::scope_key(ctx)),
        ),
        ("blob_id".to_string(), s(&metadata.blob_id)),
        ("tenant_id".to_string(), s(&metadata.tenant_id)),
        ("namespace".to_string(), s(&metadata.namespace)),
        ("name".to_string(), s(&metadata.name)),
        ("sha256".to_string(), s(&metadata.sha256)),
        ("content_type".to_string(), s(&metadata.content_type)),
        ("content_length".to_string(), n(metadata.content_length)),
        ("etag".to_string(), s(&metadata.etag)),
        (
            "metadata_json".to_string(),
            AttributeValue::S(serde_json::to_string(&metadata.metadata)?),
        ),
        (
            "tags_json".to_string(),
            AttributeValue::S(serde_json::to_string(&metadata.tags)?),
        ),
        ("created_at_ms".to_string(), n(created_at)),
        ("updated_at_ms".to_string(), n(updated_at)),
    ]);
    if !metadata.blob_group.is_empty() {
        item.insert("blob_group".to_string(), s(&metadata.blob_group));
    }
    if !metadata.kind.is_empty() {
        item.insert("kind".to_string(), s(&metadata.kind));
    }
    if let Some(expires_at) = &metadata.expires_at {
        item.insert("expires_at".to_string(), n(expires_at.seconds));
        item.insert("expiry_shard".to_string(), s(&expiry_shard(&metadata.blob_id)));
    }
    Ok(item)
}

/// True when `metadata` satisfies every filter that is set.
fn matches_filters(filters: &ListFilters, metadata: &BlobMetadata) -> bool {
    filters.name.as_ref().map_or(true, |n| &metadata.name == n)
        && filters
            .name_prefix
            .as_ref()
            .map_or(true, |p| metadata.name.starts_with(p.as_str()))
        && filters
            .blob_group
            .as_ref()
            .map_or(true, |g| &metadata.blob_group == g)
        && filters.kind.as_ref().map_or(true, |k| &metadata.kind == k)
        && filters
            .sha256
            .as_ref()
            .map_or(true, |h| &metadata.sha256 == h)
}

/// Sorts `items` newest first: descending `created_at`, then descending `blob_id`.
fn sort_newest_first(items: &mut [BlobMetadata]) {
    let created = |m: &BlobMetadata| m.created_at.map_or((0, 0), |t| (t.seconds, t.nanos));
    items.sort_by(|a, b| {
        created(b)
            .cmp(&created(a))
            .then_with(|| b.blob_id.cmp(&a.blob_id))
    });
}

/// The blobs of one name other than the newest, which is the one that stays live.
fn superseded(mut same_name: Vec<BlobMetadata>) -> Vec<BlobMetadata> {
    sort_newest_first(&mut same_name);
    same_name.into_iter().skip(1).collect()
}

/// Orders `items` newest first (ties broken by descending `blob_id`, a ULID) and returns the
/// requested window with the total number of items, exactly as the SQL repository does.
fn newest_first_page(
    mut items: Vec<BlobMetadata>,
    page_size: i64,
    offset: i64,
) -> (Vec<BlobMetadata>, i64) {
    sort_newest_first(&mut items);
    let total = items.len() as i64;
    let page = items
        .into_iter()
        .skip(offset as usize)
        .take(page_size as usize)
        .collect();
    (page, total)
}

impl DynamoDBBlobRepository {
    async fn get_item(
        &self,
        ctx: &RequestContext,
        blob_id: &str,
    ) -> BlobResult<Option<BlobMetadata>> {
        let output = self
            .client
            .get_item()
            .table_name(&self.table_name)
            .key("pk", AttributeValue::S(Self::primary_key(ctx, blob_id)))
            .key("sk", AttributeValue::S(SORT_KEY.to_string()))
            .send()
            .await
            .map_err(storage_error("get_item"))?;
        output.item().map(item_to_metadata).transpose()
    }

    async fn put_item(&self, ctx: &RequestContext, metadata: &BlobMetadata) -> BlobResult<()> {
        if metadata.tenant_id != ctx.tenant_id() {
            return Err(BlobError::InvalidInput(format!(
                "Metadata tenant_id '{}' does not match context tenant_id '{}'",
                metadata.tenant_id,
                ctx.tenant_id()
            )));
        }
        if metadata.namespace != ctx.namespace() {
            return Err(BlobError::InvalidInput(format!(
                "Metadata namespace '{}' does not match context namespace '{}'",
                metadata.namespace,
                ctx.namespace()
            )));
        }
        self.client
            .put_item()
            .table_name(&self.table_name)
            .set_item(Some(metadata_to_item(ctx, metadata)?))
            .send()
            .await
            .map_err(storage_error("put_item"))?;
        Ok(())
    }

    /// Stores `metadata` and deletes the other blobs of its name except the newest one.
    ///
    /// Returns the deleted blobs; that includes `metadata` itself when a newer blob of the
    /// same name already exists, because the newer one then wins.
    async fn put_replacing_name(
        &self,
        ctx: &RequestContext,
        metadata: &BlobMetadata,
    ) -> BlobResult<Vec<BlobMetadata>> {
        self.put_item(ctx, metadata).await?;
        let filters = ListFilters {
            name: Some(metadata.name.clone()),
            ..Default::default()
        };
        let stale = superseded(self.query_scope(ctx, &filters).await?);
        for old in &stale {
            self.delete_item(ctx, &old.blob_id).await?;
        }
        Ok(stale)
    }

    async fn delete_item(&self, ctx: &RequestContext, blob_id: &str) -> BlobResult<()> {
        self.client
            .delete_item()
            .table_name(&self.table_name)
            .key("pk", AttributeValue::S(Self::primary_key(ctx, blob_id)))
            .key("sk", AttributeValue::S(SORT_KEY.to_string()))
            .send()
            .await
            .map_err(storage_error("delete_item"))?;
        Ok(())
    }

    /// Up to `limit` blobs due at `now_secs`, oldest expiry first, from every expiry shard.
    async fn query_expired(&self, now_secs: i64, limit: i64) -> BlobResult<Vec<BlobMetadata>> {
        let mut due = Vec::new();
        for shard in 0..ddb_schema::EXPIRY_SHARDS {
            // A shard can hold at most `limit` of the overall oldest `limit`, so no more is read.
            let output = self
                .client
                .query()
                .table_name(&self.table_name)
                .index_name(ddb_schema::EXPIRY_INDEX)
                .key_condition_expression("expiry_shard = :shard AND expires_at <= :now")
                .expression_attribute_values(":shard", AttributeValue::S(shard.to_string()))
                .expression_attribute_values(":now", AttributeValue::N(now_secs.to_string()))
                .limit(i32::try_from(limit).unwrap_or(i32::MAX))
                .send()
                .await
                .map_err(storage_error("query_expired"))?;
            for item in output.items() {
                match item_to_metadata(item) {
                    Ok(metadata) => due.push(metadata),
                    Err(e) => warn!(error = %e, "Failed to parse blob metadata, skipping"),
                }
            }
        }
        due.sort_by(|a, b| {
            let key = |m: &BlobMetadata| (m.expires_at.as_ref().map(|t| t.seconds), m.blob_id.clone());
            key(a).cmp(&key(b))
        });
        due.truncate(usize::try_from(limit).unwrap_or(0));
        Ok(due)
    }

    /// Every blob of the context's scope that matches `filters`, in no particular order.
    async fn query_scope(
        &self,
        ctx: &RequestContext,
        filters: &ListFilters,
    ) -> BlobResult<Vec<BlobMetadata>> {
        let mut condition = "tenant_namespace = :tn".to_string();
        let mut query = self
            .client
            .query()
            .table_name(&self.table_name)
            .index_name(ddb_schema::NAME_INDEX)
            .expression_attribute_values(":tn", AttributeValue::S(Self::scope_key(ctx)));
        if let Some(name) = &filters.name {
            condition.push_str(" AND #name = :name");
            query = query
                .expression_attribute_names("#name", "name")
                .expression_attribute_values(":name", AttributeValue::S(name.clone()));
        } else if let Some(prefix) = &filters.name_prefix {
            condition.push_str(" AND begins_with(#name, :prefix)");
            query = query
                .expression_attribute_names("#name", "name")
                .expression_attribute_values(":prefix", AttributeValue::S(prefix.clone()));
        }
        let query = query.key_condition_expression(condition);

        let mut matched = Vec::new();
        let mut start_key = None;
        loop {
            let output = query
                .clone()
                .set_exclusive_start_key(start_key)
                .send()
                .await
                .map_err(storage_error("query"))?;
            for item in output.items() {
                match item_to_metadata(item) {
                    Ok(metadata) if matches_filters(filters, &metadata) => matched.push(metadata),
                    Ok(_) => {}
                    Err(e) => warn!(error = %e, "Failed to parse blob metadata, skipping"),
                }
            }
            start_key = output.last_evaluated_key().cloned();
            if start_key.is_none() {
                return Ok(matched);
            }
        }
    }
}

#[async_trait]
impl BlobRepository for DynamoDBBlobRepository {
    async fn get(&self, ctx: &RequestContext, blob_id: &str) -> BlobResult<Option<BlobMetadata>> {
        let start = std::time::Instant::now();
        let now = Utc::now().timestamp();
        let result = self
            .get_item(ctx, blob_id)
            .await
            .map(|found| found.filter(|m| is_live(m, now)));
        observe("get", start, &result);
        result
    }

    async fn save(
        &self,
        ctx: &RequestContext,
        metadata: &BlobMetadata,
    ) -> BlobResult<Vec<BlobMetadata>> {
        let start = std::time::Instant::now();
        let result = self.put_replacing_name(ctx, metadata).await;
        observe("save", start, &result);
        result
    }

    async fn delete(&self, ctx: &RequestContext, blob_id: &str) -> BlobResult<()> {
        let start = std::time::Instant::now();
        let result = self.delete_item(ctx, blob_id).await;
        observe("delete", start, &result);
        result
    }

    async fn list(
        &self,
        ctx: &RequestContext,
        filters: &ListFilters,
        page_size: i64,
        offset: i64,
    ) -> BlobResult<(Vec<BlobMetadata>, i64)> {
        validate_page(page_size, offset)?;
        let start = std::time::Instant::now();
        let result = self
            .query_scope(ctx, filters)
            .await
            .map(|mut items| {
                let now = Utc::now().timestamp();
                items.retain(|m| is_live(m, now));
                newest_first_page(items, page_size, offset)
            });
        observe("list", start, &result);
        result
    }

    async fn list_expired(&self, now: DateTime<Utc>, limit: i64) -> BlobResult<Vec<BlobMetadata>> {
        let start = std::time::Instant::now();
        let result = self.query_expired(now.timestamp(), limit).await;
        observe("list_expired", start, &result);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blob(id: &str, name: &str, created: i64) -> BlobMetadata {
        BlobMetadata {
            blob_id: id.into(),
            name: name.into(),
            created_at: Some(timestamp(created)),
            ..Default::default()
        }
    }

    #[test]
    fn keys_of_scopes_with_separators_in_their_ids_never_collide() {
        let a = RequestContext::new_without_auth("a#b".into(), "c".into());
        let b = RequestContext::new_without_auth("a".into(), "b#c".into());
        assert_ne!(
            DynamoDBBlobRepository::scope_key(&a),
            DynamoDBBlobRepository::scope_key(&b)
        );
        assert_ne!(
            DynamoDBBlobRepository::primary_key(&a, "x"),
            DynamoDBBlobRepository::primary_key(&b, "x")
        );
    }

    #[test]
    fn empty_namespace_key_differs_from_a_named_namespace() {
        let empty = RequestContext::new_without_auth("t".into(), String::new());
        let named = RequestContext::new_without_auth("t".into(), "ns".into());
        assert_ne!(
            DynamoDBBlobRepository::primary_key(&empty, "x"),
            DynamoDBBlobRepository::primary_key(&named, "x")
        );
    }

    #[test]
    fn page_is_newest_first_with_exact_total() {
        let items = vec![blob("a", "x", 10), blob("c", "y", 30), blob("b", "z", 20)];
        let (page, total) = newest_first_page(items, 2, 0);
        assert_eq!(total, 3);
        let ids: Vec<_> = page.iter().map(|m| m.blob_id.as_str()).collect();
        assert_eq!(ids, ["c", "b"]);
    }

    #[test]
    fn page_offset_is_applied_before_the_limit() {
        let items = vec![blob("a", "x", 10), blob("c", "y", 30), blob("b", "z", 20)];
        let (page, total) = newest_first_page(items.clone(), 2, 1);
        assert_eq!(total, 3);
        let ids: Vec<_> = page.iter().map(|m| m.blob_id.as_str()).collect();
        assert_eq!(ids, ["b", "a"]);
        assert!(newest_first_page(items, 2, 5).0.is_empty());
    }

    #[test]
    fn equal_timestamps_order_by_descending_blob_id() {
        let items = vec![blob("01", "x", 5), blob("02", "y", 5)];
        let (page, _) = newest_first_page(items, 10, 0);
        assert_eq!(page[0].blob_id, "02");
    }

    #[test]
    fn millisecond_precision_decides_which_blob_is_newest() {
        let ms = |millis: i64| BlobMetadata {
            created_at: Some(timestamp_from_millis(millis)),
            ..Default::default()
        };
        let mut a = ms(1_700_000_000_001);
        a.blob_id = "a".into();
        let mut b = ms(1_700_000_000_002);
        b.blob_id = "0".into();
        // Same second, one millisecond apart: the later one wins even with the smaller id.
        let (page, _) = newest_first_page(vec![a.clone(), b.clone()], 10, 0);
        assert_eq!(page[0].blob_id, "0");
        let stale = superseded(vec![a, b]);
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].blob_id, "a");
    }

    #[test]
    fn superseded_ties_on_the_same_millisecond_keep_the_greatest_blob_id() {
        let at = |id: &str| BlobMetadata {
            blob_id: id.into(),
            created_at: Some(timestamp_from_millis(5)),
            ..Default::default()
        };
        let stale = superseded(vec![at("01"), at("03"), at("02")]);
        let ids: Vec<_> = stale.iter().map(|m| m.blob_id.as_str()).collect();
        assert_eq!(ids, ["02", "01"]);
        assert!(superseded(vec![at("01")]).is_empty());
        assert!(superseded(vec![]).is_empty());
    }

    #[test]
    fn millis_round_trip_through_timestamps() {
        for millis in [0, 1, 999, 1_000, 1_700_000_000_123] {
            assert_eq!(
                timestamp_to_millis(&timestamp_from_millis(millis)),
                millis
            );
        }
        let sub_ms = Timestamp {
            seconds: 7,
            nanos: 123_999_999,
        };
        assert_eq!(timestamp_to_millis(&sub_ms), 7_123);
    }

    #[test]
    fn filters_require_every_set_field_to_match() {
        let mut m = blob("a", "reports/q1.csv", 1);
        m.kind = "csv".into();
        let filters = ListFilters {
            name_prefix: Some("reports/".into()),
            kind: Some("csv".into()),
            ..Default::default()
        };
        assert!(matches_filters(&filters, &m));
        assert!(!matches_filters(
            &ListFilters {
                name_prefix: Some("Reports/".into()),
                ..Default::default()
            },
            &m
        ));
        assert!(!matches_filters(
            &ListFilters {
                name: Some("reports/".into()),
                ..Default::default()
            },
            &m
        ));
    }

    #[test]
    fn expiry_shard_is_fnv1a_so_rows_are_found_in_the_shard_they_were_written_to() {
        // Expected values come from an independent FNV-1a computation, not from this code.
        assert_eq!(expiry_shard("01ARZ3NDEKTSV4RRFFQ69G5FAV"), "0");
        assert_eq!(expiry_shard("blob-1"), "12");
        assert_eq!(expiry_shard("a"), "12");
    }

    #[test]
    fn only_blobs_expiring_after_now_are_live() {
        let mut m = blob("id", "n", 1);
        assert!(is_live(&m, 100), "no expiry never expires");
        m.expires_at = Some(timestamp(101));
        assert!(is_live(&m, 100));
        m.expires_at = Some(timestamp(100));
        assert!(!is_live(&m, 100), "expiry at now is expired");
    }

    #[test]
    fn an_expiring_item_carries_its_shard_and_a_permanent_one_stays_out_of_the_index() {
        let ctx = RequestContext::new_without_auth("t".into(), "ns".into());
        let mut m = blob("blob-1", "n", 1);
        m.tenant_id = "t".into();
        m.namespace = "ns".into();
        let permanent = metadata_to_item(&ctx, &m).unwrap();
        assert!(!permanent.contains_key("expiry_shard"));
        m.expires_at = Some(timestamp(50));
        let expiring = metadata_to_item(&ctx, &m).unwrap();
        assert_eq!(attr_s(&expiring, "expiry_shard").as_deref(), Some("12"));
    }

    #[test]
    fn item_round_trips_through_metadata() {
        let ctx = RequestContext::new_without_auth("t".into(), "ns".into());
        let mut m = blob("id1", "n", 42);
        m.created_at = Some(timestamp_from_millis(42_123));
        m.tenant_id = "t".into();
        m.namespace = "ns".into();
        m.sha256 = "h".repeat(64);
        m.expires_at = Some(timestamp(99));
        m.metadata.insert("k".into(), "v".into());
        let back = item_to_metadata(&metadata_to_item(&ctx, &m).unwrap()).unwrap();
        assert_eq!(back.blob_id, "id1");
        assert_eq!(back.created_at, Some(timestamp_from_millis(42_123)));
        assert_eq!(back.expires_at, Some(timestamp(99)));
        assert_eq!(back.metadata.get("k").map(String::as_str), Some("v"));
    }
}
