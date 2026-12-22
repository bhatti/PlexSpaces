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

//! Attribute encoding, paged queries, conditional writes and batch deletes shared by every
//! DynamoDB table.
//!
//! ## Why
//! All four tables use the same `pk`/`sk` shape and the same paging, size and retry rules.
//! Writing those once keeps the per-table files about data, not about the SDK.

use super::DynamoDBJournalStorage;
use crate::storage::support::Scope;
use aws_sdk_dynamodb::error::{DisplayErrorContext, ProvideErrorMetadata};
use aws_sdk_dynamodb::operation::query::builders::QueryFluentBuilder;
use aws_sdk_dynamodb::primitives::Blob;
use aws_sdk_dynamodb::types::{AttributeValue, DeleteRequest, WriteRequest};
use plexspaces_common::stable_bucket;
use plexspaces_proto::prost_types::Timestamp;
use plexspaces_service_traits::{JournalError, JournalResult};
use prost::Message;
use std::collections::HashMap;
use std::time::Duration;

/// One DynamoDB item.
pub(super) type Item = HashMap<String, AttributeValue>;

/// Sort-key prefix of journal entries.
pub(super) const ENTRY_PREFIX: &str = "ENTRY#";
/// Sort-key prefix of actor events.
pub(super) const EVENT_PREFIX: &str = "EVENT#";
/// Sort key of the single latest checkpoint row.
pub(super) const CHECKPOINT_SK: &str = "CHECKPOINT";
/// Sort-key prefix of reminders.
pub(super) const REMINDER_PREFIX: &str = "REMINDER#";

/// Shards of the scope index. A scope's rows are spread over this many index partitions so a
/// write-heavy namespace does not concentrate on one hot key; a namespace purge reads all of them.
pub(super) const SCOPE_SHARDS: u64 = 8;

/// DynamoDB rejects items above 400 KB (attribute names and values together).
const MAX_ITEM_BYTES: usize = 400 * 1024;

/// Items requested per query page; DynamoDB also caps a page at 1 MB.
const PAGE_LIMIT: i32 = 500;

/// DynamoDB allows at most 25 requests per `BatchWriteItem`.
const BATCH_LIMIT: usize = 25;
/// Attempts (including the first) for a batch whose items come back unprocessed.
const BATCH_ATTEMPTS: u32 = 8;
const BATCH_BACKOFF: Duration = Duration::from_millis(50);

/// Wrap an SDK error as `JournalError::Storage` naming the failed operation.
pub(super) fn sdk_err<E: std::error::Error>(
    operation: &'static str,
) -> impl FnOnce(E) -> JournalError {
    move |e| {
        JournalError::Storage(format!(
            "DynamoDB {operation} failed: {}",
            DisplayErrorContext(e)
        ))
    }
}

/// Whether a conditional write was rejected because its condition did not hold.
pub(super) fn condition_failed(error: &impl ProvideErrorMetadata) -> bool {
    error.code() == Some("ConditionalCheckFailedException")
}

/// Random delay in `0..=ceiling` (full jitter), so contending writers spread out.
pub(super) fn jitter(ceiling: Duration) -> Duration {
    let millis = ceiling.as_millis().max(1);
    Duration::from_millis((ulid::Ulid::new().random() % (millis + 1)) as u64)
}

/// Sort key `{prefix}{sequence}` with the sequence zero-padded to the width of `u64::MAX`,
/// so DynamoDB's string order is numeric order and sequence ranges are key ranges.
pub(super) fn sequence_key(prefix: &str, sequence: u64) -> String {
    format!("{prefix}{sequence:020}")
}

/// Milliseconds of a proto timestamp.
pub(super) fn timestamp_ms(ts: &Option<Timestamp>) -> JournalResult<i64> {
    crate::storage::support::proto_timestamp_to_unix_ms(ts)
}

/// Injective text form of a scope: `{tenant byte length}.{tenant}/{namespace byte length}.{namespace}`.
///
/// The length prefixes make the encoding unambiguous for any characters in the names (`/`,
/// `#`, digits), so distinct scopes never produce the same string and a scope can never be a
/// prefix-collision of another; the partition key `{scope key}/{actor id}` is therefore
/// injective in `(tenant, namespace, actor id)`.
pub(super) fn scope_key(scope: Scope<'_>) -> String {
    format!(
        "{}.{}/{}.{}",
        scope.tenant.len(),
        scope.tenant,
        scope.namespace.len(),
        scope.namespace
    )
}

/// Scope-index partition of `scope`'s rows for `shard`.
pub(super) fn scope_shard(scope: Scope<'_>, shard: u64) -> String {
    format!("{}#{shard}", scope_key(scope))
}

/// The actor a row belongs to: its scope, id and the derived partition key.
pub(super) struct ActorKey<'a> {
    pub(super) scope: Scope<'a>,
    pub(super) actor_id: &'a str,
    /// Partition key `{scope key}/{actor id}`.
    pub(super) pk: String,
}

impl<'a> ActorKey<'a> {
    pub(super) fn new(scope: Scope<'a>, actor_id: &'a str) -> Self {
        Self {
            scope,
            actor_id,
            pk: format!("{}/{actor_id}", scope_key(scope)),
        }
    }
}

/// Attributes every row carries: the keys, the scope (for readers and administrators) and the
/// scope-index partition that lets a namespace purge find the row without a table scan.
pub(super) fn key_item(key: &ActorKey<'_>, sort_key: String) -> Item {
    Item::from([
        ("pk".to_string(), AttributeValue::S(key.pk.clone())),
        ("sk".to_string(), AttributeValue::S(sort_key)),
        (
            "tenant_id".to_string(),
            AttributeValue::S(key.scope.tenant.to_string()),
        ),
        (
            "namespace".to_string(),
            AttributeValue::S(key.scope.namespace.to_string()),
        ),
        (
            "scope_shard".to_string(),
            AttributeValue::S(scope_shard(
                key.scope,
                stable_bucket(key.actor_id, SCOPE_SHARDS),
            )),
        ),
    ])
}

/// Add a numeric attribute.
pub(super) fn put_number(item: &mut Item, name: &str, value: impl ToString) {
    item.insert(name.to_string(), AttributeValue::N(value.to_string()));
}

/// Add a string attribute.
pub(super) fn put_string(item: &mut Item, name: &str, value: impl Into<String>) {
    item.insert(name.to_string(), AttributeValue::S(value.into()));
}

/// Add the protobuf-encoded `message` as a binary attribute.
pub(super) fn put_message(
    item: &mut Item,
    name: &str,
    message: &impl Message,
) -> JournalResult<()> {
    let mut bytes = Vec::with_capacity(message.encoded_len());
    message
        .encode(&mut bytes)
        .map_err(|e| JournalError::Serialization(format!("Failed to encode {name}: {e}")))?;
    item.insert(name.to_string(), AttributeValue::B(Blob::new(bytes)));
    Ok(())
}

/// Decode the protobuf message in a binary attribute; a missing or undecodable attribute is an error.
pub(super) fn decode_message<M: Message + Default>(item: &Item, name: &str) -> JournalResult<M> {
    let blob = item.get(name).and_then(|v| v.as_b().ok()).ok_or_else(|| {
        JournalError::Serialization(format!("stored item has no binary attribute {name}"))
    })?;
    M::decode(blob.as_ref())
        .map_err(|e| JournalError::Serialization(format!("Failed to decode stored {name}: {e}")))
}

/// Numeric attribute of an item.
pub(super) fn number_of(item: &Item, name: &str) -> Option<i64> {
    item.get(name)?.as_n().ok()?.parse().ok()
}

/// Sequence encoded in an item's sort key (`{prefix}{sequence}`).
pub(super) fn sequence_of(item: &Item, prefix: &str) -> JournalResult<u64> {
    item.get("sk")
        .and_then(|v| v.as_s().ok())
        .and_then(|sk| sk.strip_prefix(prefix))
        .and_then(|digits| digits.parse().ok())
        .ok_or_else(|| JournalError::Serialization(format!("stored item has no {prefix} sort key")))
}

/// Size DynamoDB bills an item at: attribute names plus string, number and binary values.
pub(super) fn item_bytes(item: &Item) -> usize {
    item.iter()
        .map(|(name, value)| {
            name.len()
                + match value {
                    AttributeValue::S(s) | AttributeValue::N(s) => s.len(),
                    AttributeValue::B(b) => b.as_ref().len(),
                    _ => 0,
                }
        })
        .sum()
}

/// Reject an item DynamoDB would refuse, with a message that names the limit.
pub(super) fn ensure_fits(item: &Item, what: &str) -> JournalResult<()> {
    let size = item_bytes(item);
    if size > MAX_ITEM_BYTES {
        return Err(JournalError::Unsupported(format!(
            "{what} of {size} bytes exceeds the DynamoDB item limit of {MAX_ITEM_BYTES} bytes"
        )));
    }
    Ok(())
}

/// Delete request for the row at partition key `pk` / `sort_key`.
fn delete_request(pk: &str, sort_key: &str) -> JournalResult<WriteRequest> {
    let delete = DeleteRequest::builder()
        .key("pk", AttributeValue::S(pk.to_string()))
        .key("sk", AttributeValue::S(sort_key.to_string()))
        .build()
        .map_err(|e| JournalError::Storage(format!("Failed to build delete request: {e}")))?;
    Ok(WriteRequest::builder().delete_request(delete).build())
}

/// Page through a query and return every item.
pub(super) async fn collect_pages(query: QueryFluentBuilder) -> JournalResult<Vec<Item>> {
    collect_limited(query, usize::MAX, None).await
}

/// Page through a query until `limit` items are collected or it is exhausted, starting after `start`.
pub(super) async fn collect_limited(
    query: QueryFluentBuilder,
    limit: usize,
    mut start: Option<Item>,
) -> JournalResult<Vec<Item>> {
    let mut items = Vec::new();
    while items.len() < limit {
        let wanted = (limit - items.len()).min(PAGE_LIMIT as usize) as i32;
        let page = query
            .clone()
            .limit(wanted)
            .set_exclusive_start_key(start)
            .send()
            .await
            .map_err(sdk_err("query"))?;
        items.extend_from_slice(page.items());
        start = page.last_evaluated_key().cloned();
        if start.is_none() {
            break;
        }
    }
    items.truncate(limit);
    Ok(items)
}

impl DynamoDBJournalStorage {
    /// Query every row of the actor whose sort key starts with `prefix`.
    pub(super) fn rows_with_prefix(
        &self,
        table: &str,
        key: &ActorKey<'_>,
        prefix: &str,
    ) -> QueryFluentBuilder {
        self.client
            .query()
            .table_name(table)
            .consistent_read(true)
            .key_condition_expression("pk = :pk AND begins_with(sk, :prefix)")
            .expression_attribute_values(":pk", AttributeValue::S(key.pk.clone()))
            .expression_attribute_values(":prefix", AttributeValue::S(prefix.to_string()))
    }

    /// Query rows of the actor with `prefix` and a sequence in `from..=to`, ascending.
    pub(super) fn sequence_range(
        &self,
        table: &str,
        key: &ActorKey<'_>,
        prefix: &str,
        from: u64,
        to: u64,
    ) -> QueryFluentBuilder {
        self.client
            .query()
            .table_name(table)
            .consistent_read(true)
            .key_condition_expression("pk = :pk AND sk BETWEEN :from AND :to")
            .expression_attribute_values(":pk", AttributeValue::S(key.pk.clone()))
            .expression_attribute_values(":from", AttributeValue::S(sequence_key(prefix, from)))
            .expression_attribute_values(":to", AttributeValue::S(sequence_key(prefix, to)))
    }

    /// Store one item, replacing any row with the same key.
    pub(super) async fn put_item(&self, table: &str, item: Item) -> JournalResult<()> {
        self.client
            .put_item()
            .table_name(table)
            .set_item(Some(item))
            .send()
            .await
            .map(|_| ())
            .map_err(sdk_err("put_item"))
    }

    /// Delete every row `query` yields in partition `pk` (it must project `sk`), page by page; returns the count.
    pub(super) async fn delete_matching(
        &self,
        table: &str,
        pk: &str,
        query: QueryFluentBuilder,
    ) -> JournalResult<u64> {
        let mut deleted = 0;
        let mut start = None;
        loop {
            let page = query
                .clone()
                .limit(PAGE_LIMIT)
                .set_exclusive_start_key(start)
                .send()
                .await
                .map_err(sdk_err("query"))?;
            let requests = page
                .items()
                .iter()
                .map(|item| sort_key_of(item).and_then(|sk| delete_request(pk, sk)))
                .collect::<JournalResult<Vec<_>>>()?;
            deleted += requests.len() as u64;
            self.batch_write(table, requests).await?;
            start = page.last_evaluated_key().cloned();
            if start.is_none() {
                return Ok(deleted);
            }
        }
    }

    /// Delete the given `(partition key, sort key)` rows.
    pub(super) async fn delete_rows(
        &self,
        table: &str,
        rows: &[(String, String)],
    ) -> JournalResult<()> {
        let requests = rows
            .iter()
            .map(|(pk, sk)| delete_request(pk, sk))
            .collect::<JournalResult<Vec<_>>>()?;
        self.batch_write(table, requests).await
    }

    /// Write requests in chunks of 25, retrying whatever DynamoDB leaves unprocessed.
    async fn batch_write(&self, table: &str, requests: Vec<WriteRequest>) -> JournalResult<()> {
        for chunk in requests.chunks(BATCH_LIMIT) {
            let mut pending = chunk.to_vec();
            for attempt in 0..BATCH_ATTEMPTS {
                if attempt > 0 {
                    tokio::time::sleep(jitter(BATCH_BACKOFF * 2u32.pow(attempt - 1))).await;
                }
                let output = self
                    .client
                    .batch_write_item()
                    .request_items(table, pending)
                    .send()
                    .await
                    .map_err(sdk_err("batch_write_item"))?;
                pending = output
                    .unprocessed_items()
                    .and_then(|unprocessed| unprocessed.get(table))
                    .cloned()
                    .unwrap_or_default();
                if pending.is_empty() {
                    break;
                }
            }
            if !pending.is_empty() {
                return Err(JournalError::Storage(format!(
                    "DynamoDB batch_write_item left {} requests unprocessed for table {table}",
                    pending.len()
                )));
            }
        }
        Ok(())
    }
}

/// The `sk` string of an item.
pub(super) fn sort_key_of(item: &Item) -> JournalResult<&str> {
    item.get("sk")
        .and_then(|v| v.as_s().ok())
        .map(String::as_str)
        .ok_or_else(|| JournalError::Serialization("stored item has no sort key".to_string()))
}
