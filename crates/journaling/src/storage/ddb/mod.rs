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

//! DynamoDB-backed `JournalStorage` (feature `ddb-backend`).
//!
//! ## Why
//! AWS deployments need a managed, serverless journal. Each logical table (entries,
//! checkpoints, events, reminders) is a DynamoDB table named `{prefix}-{kind}`, created
//! on first use, with a tenant-scoped actor key as partition key so one actor's data is
//! contiguous and two tenants' same-named actors never share a partition.
//!
//! ## Layout
//! - `tables`: table creation and the scope and reminders GSIs
//! - `items`: attribute encoding, paged queries, batch deletes and the 400 KB item guard
//! - `append`: append-only writes with storage-assigned sequences (shared by entries and events)
//! - `entries`, `checkpoints`, `events`, `reminders`, `stats`, `purge`: one file per data kind
//! - `metrics`: duration histograms
//!
//! ## Key schema (all tables: `pk` = scoped actor key, `sk` = sort key, both strings)
//! `pk` is `{tenant byte length}.{tenant}/{namespace byte length}.{namespace}/{actor id}`. The
//! length prefixes make the key injective for any characters in the names, so no two
//! `(tenant, namespace, actor)` triples share a `pk`. Every row also stores `tenant_id`,
//! `namespace` and `scope_shard` (`{scope}#{0..8}`, the shard chosen by a stable hash of the
//! actor id). Every table has a keys-only GSI `scope_index` on `scope_shard`; a namespace purge
//! queries its eight shards instead of scanning the table.
//!
//! | table | sort key | payload attribute |
//! |-------|----------|-------------------|
//! | entries | `ENTRY#{sequence:020}` | `entry_data` (encoded `JournalEntry`), `ts_ms` |
//! | checkpoints | `CHECKPOINT` (one latest row per actor) | `checkpoint_data`, `sequence` |
//! | events | `EVENT#{sequence:020}` | `event_data` (encoded `ActorEvent`), `ts_ms` |
//! | reminders | `REMINDER#{name}` | `reminder_data` (without the fire time and attempt counter), `next_fire_ms` (the fire time), `delivery_attempts`, `due_bucket` (active and scheduled only) |
//!
//! Sequences are zero-padded to 20 digits, so DynamoDB's string order is numeric order and
//! replay, truncation and paging are key-range queries. The reminders table has a sparse GSI
//! `due_index` (`due_bucket` hash, `next_fire_ms` range); `due_bucket` is a stable hash of the
//! actor id modulo 8 so index writes are spread over eight partitions.
//!
//! ## Semantics and limits
//! - **Append-only**: every append is conditional on the key not existing. A sequence of 0 is
//!   assigned from the actor's last stored key (strongly consistent) and retried with jitter if
//!   another writer took it; an explicit duplicate is `JournalError::SequenceConflict`. Assigned
//!   sequences are increasing and unique across writers.
//! - **Batches** are one `TransactWriteItems` call, hence all-or-none and at most 100 rows.
//! - **Items** are limited to 400 KB (payload plus attribute names); larger entries, events,
//!   checkpoints or reminders are rejected with `JournalError::Unsupported`.
//! - **Checkpoints**: one row per actor, replaced only by a save whose sequence is not lower.
//! - **Statistics**: per actor only; scope-wide statistics are `JournalError::Unsupported`. Oldest
//!   and newest entry times are those of the first and last entry by sequence.
//! - **Namespace purge** reads the keys-only `scope_index` (no table scan), so it costs in
//!   proportion to the rows removed; index reads are eventually consistent, so purge after the
//!   namespace's actors stopped writing. The GSI roughly doubles the write cost of a row (a
//!   keys-only index entry per write).
//! - Every decode failure is an error; no row is skipped.

mod append;
mod checkpoints;
mod entries;
mod events;
mod items;
mod metrics;
mod purge;
mod reminders;
mod stats;
mod tables;

use self::metrics::DdbMetrics;
use self::items::ActorKey;
use self::tables::Tables;
use crate::storage::support::Scope;
use crate::{ActorEvent, ActorHistory, Checkpoint, JournalEntry, JournalStats};
use async_trait::async_trait;
use aws_sdk_dynamodb::Client as DynamoDbClient;
use plexspaces_common::RequestContext;
use plexspaces_proto::common::v1::{PageRequest, PageResponse};
use plexspaces_proto::timer::v1::ReminderState;
use plexspaces_service_traits::{JournalResult, CheckpointStore, EventStore, JournalEntryStore, ReminderStore, ScopedPurge};
use std::time::SystemTime;

/// DynamoDB JournalStorage implementation.
#[derive(Clone)]
pub struct DynamoDBJournalStorage {
    client: DynamoDbClient,
    tables: Tables,
    metrics: DdbMetrics,
}

impl DynamoDBJournalStorage {
    /// Create a new DynamoDB JournalStorage, creating missing tables.
    ///
    /// ## Arguments
    /// * `region` - AWS region (e.g., "us-east-1")
    /// * `table_prefix` - Table name prefix
    /// * `endpoint_url` - Optional endpoint URL (for DynamoDB Local testing)
    pub async fn new(
        region: String,
        table_prefix: String,
        endpoint_url: Option<String>,
    ) -> JournalResult<Self> {
        let mut loader = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region(aws_config::Region::new(region.clone()));
        if let Some(endpoint) = endpoint_url {
            loader = loader.endpoint_url(endpoint);
        }
        let client = DynamoDbClient::new(&loader.load().await);

        let tables = Tables::new(&table_prefix);
        tables.ensure_all(&client).await?;
        tracing::debug!(table_prefix = %table_prefix, region = %region, "DynamoDB JournalStorage initialized");

        Ok(Self {
            client,
            tables,
            metrics: DdbMetrics::new(),
        })
    }
}

#[async_trait]
impl JournalEntryStore for DynamoDBJournalStorage {
    async fn append_entry(&self, ctx: &RequestContext, entry: &JournalEntry) -> JournalResult<u64> {
        let scope = Scope::of(ctx)?;
        self.metrics.append.time(self.put_entry(scope, entry)).await
    }

    async fn append_batch(
        &self,
        ctx: &RequestContext,
        entries: &[JournalEntry],
    ) -> JournalResult<(u64, u64, usize)> {
        let scope = Scope::of(ctx)?;
        self.metrics.append.time(self.put_entries(scope, entries)).await
    }

    async fn replay_from(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        from_sequence: u64,
    ) -> JournalResult<Vec<JournalEntry>> {
        let key = ActorKey::new(Scope::of(ctx)?, actor_id);
        self.metrics
            .replay
            .time(self.read_entries(&key, from_sequence))
            .await
    }

    async fn truncate_to(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        sequence: u64,
    ) -> JournalResult<u64> {
        let key = ActorKey::new(Scope::of(ctx)?, actor_id);
        self.delete_entries_through(&key, sequence).await
    }

    async fn get_stats(
        &self,
        ctx: &RequestContext,
        actor_id: Option<&str>,
    ) -> JournalResult<JournalStats> {
        self.collect_stats(Scope::of(ctx)?, actor_id).await
    }

    async fn flush(&self) -> JournalResult<()> {
        // DynamoDB writes are durable when acknowledged; there is nothing to flush.
        Ok(())
    }
}

#[async_trait]
impl CheckpointStore for DynamoDBJournalStorage {
    async fn get_latest_checkpoint(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
    ) -> JournalResult<Checkpoint> {
        let key = ActorKey::new(Scope::of(ctx)?, actor_id);
        self.metrics
            .checkpoint
            .time(self.load_checkpoint(&key))
            .await
    }

    async fn save_checkpoint(
        &self,
        ctx: &RequestContext,
        checkpoint: &Checkpoint,
    ) -> JournalResult<()> {
        let scope = Scope::of(ctx)?;
        self.metrics
            .checkpoint
            .time(self.store_checkpoint(scope, checkpoint))
            .await
    }

    /// DynamoDB keeps one checkpoint per actor (each save replaces the last), so there is
    /// never anything older to prune.
    async fn prune_checkpoints(
        &self,
        ctx: &RequestContext,
        _actor_id: &str,
        _retain: u32,
    ) -> JournalResult<u64> {
        Scope::of(ctx)?;
        Ok(0)
    }
}

#[async_trait]
impl ScopedPurge for DynamoDBJournalStorage {
    async fn purge_actor(&self, ctx: &RequestContext, actor_id: &str) -> JournalResult<u64> {
        let key = ActorKey::new(Scope::of(ctx)?, actor_id);
        self.purge_actor_rows(&key).await
    }

    async fn purge_namespace(&self, ctx: &RequestContext) -> JournalResult<u64> {
        self.purge_scope_rows(Scope::of(ctx)?).await
    }
}

#[async_trait]
impl EventStore for DynamoDBJournalStorage {
    async fn last_event_sequence(&self, ctx: &RequestContext, actor_id: &str) -> JournalResult<u64> {
        let key = ActorKey::new(Scope::of(ctx)?, actor_id);
        self.last_event_sequence_of(&key).await
    }

    async fn truncate_events_to(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        sequence: u64,
    ) -> JournalResult<u64> {
        let key = ActorKey::new(Scope::of(ctx)?, actor_id);
        self.delete_events_through(&key, sequence).await
    }

    async fn append_event(&self, ctx: &RequestContext, event: &ActorEvent) -> JournalResult<u64> {
        let scope = Scope::of(ctx)?;
        self.metrics.append.time(self.put_event(scope, event)).await
    }

    async fn append_events_batch(
        &self,
        ctx: &RequestContext,
        events: &[ActorEvent],
    ) -> JournalResult<(u64, u64, usize)> {
        let scope = Scope::of(ctx)?;
        self.metrics.append.time(self.put_events(scope, events)).await
    }

    async fn replay_events_from(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        from_sequence: u64,
    ) -> JournalResult<Vec<ActorEvent>> {
        let key = ActorKey::new(Scope::of(ctx)?, actor_id);
        self.metrics
            .replay
            .time(self.read_events(&key, from_sequence))
            .await
    }

    async fn replay_events_from_paginated(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        from_sequence: u64,
        page_request: &PageRequest,
    ) -> JournalResult<(Vec<ActorEvent>, PageResponse)> {
        let key = ActorKey::new(Scope::of(ctx)?, actor_id);
        self.metrics
            .replay
            .time(self.read_events_page(&key, from_sequence, page_request))
            .await
    }

    async fn get_actor_history(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
    ) -> JournalResult<ActorHistory> {
        let key = ActorKey::new(Scope::of(ctx)?, actor_id);
        self.read_history(&key).await
    }

    async fn get_actor_history_paginated(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        page_request: &PageRequest,
    ) -> JournalResult<ActorHistory> {
        let key = ActorKey::new(Scope::of(ctx)?, actor_id);
        self.read_history_page(&key, page_request).await
    }
}

#[async_trait]
impl ReminderStore for DynamoDBJournalStorage {
    async fn register_reminder(
        &self,
        ctx: &RequestContext,
        reminder_state: &ReminderState,
    ) -> JournalResult<()> {
        self.put_reminder(Scope::of(ctx)?, reminder_state).await
    }

    async fn unregister_reminder(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        reminder_name: &str,
    ) -> JournalResult<()> {
        let key = ActorKey::new(Scope::of(ctx)?, actor_id);
        self.delete_reminder(&key, reminder_name).await
    }

    async fn unregister_reminder_if_matches(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        reminder_name: &str,
        expected_next_fire_ms: u64,
    ) -> JournalResult<bool> {
        let key = ActorKey::new(Scope::of(ctx)?, actor_id);
        self.delete_reminder_if_due_at(&key, reminder_name, expected_next_fire_ms)
            .await
    }

    async fn load_reminders(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
    ) -> JournalResult<Vec<ReminderState>> {
        let key = ActorKey::new(Scope::of(ctx)?, actor_id);
        self.read_active_reminders(&key).await
    }

    async fn update_reminder(
        &self,
        ctx: &RequestContext,
        reminder_state: &ReminderState,
    ) -> JournalResult<()> {
        self.replace_reminder(Scope::of(ctx)?, reminder_state).await
    }

    async fn claim_due_reminder(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        reminder_name: &str,
        expected_next_fire_ms: u64,
        new_next_fire_ms: u64,
    ) -> JournalResult<bool> {
        let scope = Scope::of(ctx)?;
        let key = ActorKey::new(scope, actor_id);
        self.claim_reminder(&key, reminder_name, expected_next_fire_ms, new_next_fire_ms)
            .await
    }

    async fn update_reminder_if_matches(
        &self,
        ctx: &RequestContext,
        reminder_state: &ReminderState,
        expected_next_fire_ms: u64,
    ) -> JournalResult<bool> {
        self.put_reminder_if_due_at(Scope::of(ctx)?, reminder_state, expected_next_fire_ms)
            .await
    }

    async fn query_due_reminders(
        &self,
        before_time: SystemTime,
        limit: usize,
    ) -> JournalResult<Vec<ReminderState>> {
        self.read_due_reminders(before_time, limit).await
    }
}

#[cfg(test)]
mod tests;
