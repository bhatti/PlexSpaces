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

//! Purging an actor's or a namespace's rows from every table.
//!
//! ## Why
//! Removing an application must also remove its durable state, and only that application's:
//! the purge is exactly one tenant and namespace. An actor purge is a few key-range queries on
//! its partition. A namespace purge queries the keys-only scope index (`scope_shard`, one
//! query chain per shard per table) instead of scanning the tables, then batch-deletes the
//! keys, so its cost is proportional to the rows purged, not to the table size.
//!
//! Index reads are eventually consistent: a row written in the last moments before the purge
//! can be missed, so purge after the namespace's actors have stopped writing.

use super::items::{scope_shard, sdk_err, sort_key_of, ActorKey, Item, SCOPE_SHARDS};
use super::tables::SCOPE_INDEX;
use super::DynamoDBJournalStorage;
use crate::storage::support::Scope;
use aws_sdk_dynamodb::types::AttributeValue;
use plexspaces_service_traits::{JournalError, JournalResult};

impl DynamoDBJournalStorage {
    /// Delete every row of the actor in every table; returns the number deleted.
    pub(super) async fn purge_actor_rows(&self, key: &ActorKey<'_>) -> JournalResult<u64> {
        let mut deleted = 0;
        for table in self.tables.all() {
            let query = self
                .client
                .query()
                .table_name(table)
                .consistent_read(true)
                .key_condition_expression("pk = :pk")
                .expression_attribute_values(":pk", AttributeValue::S(key.pk.clone()))
                .projection_expression("sk");
            deleted += self.delete_matching(table, &key.pk, query).await?;
        }
        Ok(deleted)
    }

    /// Delete every row of every actor in `scope`; returns the number deleted.
    pub(super) async fn purge_scope_rows(&self, scope: Scope<'_>) -> JournalResult<u64> {
        let mut deleted = 0;
        for table in self.tables.all() {
            for shard in 0..SCOPE_SHARDS {
                let mut start = None;
                loop {
                    let page = self
                        .client
                        .query()
                        .table_name(table)
                        .index_name(SCOPE_INDEX)
                        .key_condition_expression("scope_shard = :shard")
                        .expression_attribute_values(
                            ":shard",
                            AttributeValue::S(scope_shard(scope, shard)),
                        )
                        .set_exclusive_start_key(start)
                        .send()
                        .await
                        .map_err(sdk_err("query"))?;
                    let rows = page
                        .items()
                        .iter()
                        .map(row_key)
                        .collect::<JournalResult<Vec<_>>>()?;
                    self.delete_rows(table, &rows).await?;
                    deleted += rows.len() as u64;
                    start = page.last_evaluated_key().cloned();
                    if start.is_none() {
                        break;
                    }
                }
            }
        }
        Ok(deleted)
    }
}

/// `(pk, sk)` of an indexed item.
fn row_key(item: &Item) -> JournalResult<(String, String)> {
    let pk = item
        .get("pk")
        .and_then(|v| v.as_s().ok())
        .ok_or_else(|| JournalError::Serialization("stored item has no partition key".to_string()))?;
    Ok((pk.clone(), sort_key_of(item)?.to_string()))
}
