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

//! Per-actor journal statistics.
//!
//! ## Why
//! Scope-wide statistics (every actor of a tenant and namespace) would need a scan of the
//! scope's rows, so only per-actor statistics are served and a scope-wide request is an
//! explicit [`JournalError::Unsupported`]. The entry count is a
//! `Select::Count` query (no payloads transferred); the oldest and newest timestamps are
//! those of the first and last entry by sequence.

use super::items::{number_of, sdk_err, ActorKey, CHECKPOINT_SK, ENTRY_PREFIX};
use super::DynamoDBJournalStorage;
use crate::storage::support::{journal_stats, EntryRange, Scope};
use crate::JournalStats;
use aws_sdk_dynamodb::types::{AttributeValue, Select};
use plexspaces_service_traits::{JournalError, JournalResult};
use std::collections::HashMap;

impl DynamoDBJournalStorage {
    /// Statistics for one actor.
    pub(super) async fn collect_stats(
        &self,
        scope: Scope<'_>,
        actor_id: Option<&str>,
    ) -> JournalResult<JournalStats> {
        let Some(actor_id) = actor_id else {
            return Err(JournalError::Unsupported(
                "scope-wide journal statistics would need scanning every row of the scope; request one actor".to_string(),
            ));
        };
        let key = ActorKey::new(scope, actor_id);
        let range = self.entry_range(&key).await?;
        let checkpoints = self.checkpoint_count(&key).await?;
        let by_actor = HashMap::from([(actor_id.to_string(), range.count)]);
        Ok(journal_stats(range, checkpoints, by_actor))
    }

    async fn entry_range(&self, key: &ActorKey<'_>) -> JournalResult<EntryRange> {
        let entries = || self.rows_with_prefix(&self.tables.entries, key, ENTRY_PREFIX);
        let mut count = 0;
        let mut start = None;
        loop {
            let page = entries()
                .select(Select::Count)
                .set_exclusive_start_key(start)
                .send()
                .await
                .map_err(sdk_err("query"))?;
            count += u64::try_from(page.count()).unwrap_or_default();
            start = page.last_evaluated_key().cloned();
            if start.is_none() {
                break;
            }
        }
        let edge_ms = |forward: bool| async move {
            let page = entries()
                .scan_index_forward(forward)
                .limit(1)
                .projection_expression("ts_ms")
                .send()
                .await
                .map_err(sdk_err("query"))?;
            Ok::<_, JournalError>(
                page.items()
                    .first()
                    .and_then(|item| number_of(item, "ts_ms")),
            )
        };
        Ok(EntryRange {
            count,
            oldest_ms: edge_ms(true).await?,
            newest_ms: edge_ms(false).await?,
        })
    }

    async fn checkpoint_count(&self, key: &ActorKey<'_>) -> JournalResult<u64> {
        let output = self
            .client
            .get_item()
            .table_name(&self.tables.checkpoints)
            .consistent_read(true)
            .key("pk", AttributeValue::S(key.pk.clone()))
            .key("sk", AttributeValue::S(CHECKPOINT_SK.to_string()))
            .projection_expression("pk")
            .send()
            .await
            .map_err(sdk_err("get_item"))?;
        Ok(u64::from(output.item().is_some()))
    }
}
