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

//! A [`JournalStorage`] that delegates to an inner store and fails flush or append on demand,
//! so tests can exercise the facet's error paths against the real storage contract.

use crate::{
    CheckpointStore, EventStore, JournalEntryStore, JournalError, JournalResult, JournalStorage,
    ReminderStore, ScopedPurge,
};
use async_trait::async_trait;
use plexspaces_common::RequestContext;
use plexspaces_proto::common::v1::{PageRequest, PageResponse};
use plexspaces_service_traits::journal_storage::{
    ActorEvent, ActorHistory, Checkpoint, JournalEntry, JournalStats, ReminderState,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::SystemTime;

/// Delegating storage with injectable failures.
pub(super) struct FaultyStorage {
    inner: Arc<dyn JournalStorage>,
    /// When set, `flush` fails.
    pub fail_flush: AtomicBool,
    /// When set, `append_entry` fails.
    pub fail_append: AtomicBool,
}

impl FaultyStorage {
    pub(super) fn new(inner: Arc<dyn JournalStorage>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            fail_flush: AtomicBool::new(false),
            fail_append: AtomicBool::new(false),
        })
    }
}

#[async_trait]
impl JournalEntryStore for FaultyStorage {
    async fn append_entry(&self, ctx: &RequestContext, entry: &JournalEntry) -> JournalResult<u64> {
        if self.fail_append.load(Ordering::SeqCst) {
            return Err(JournalError::Storage("injected append failure".to_string()));
        }
        self.inner.append_entry(ctx, entry).await
    }

    async fn append_batch(
        &self,
        ctx: &RequestContext,
        entries: &[JournalEntry],
    ) -> JournalResult<(u64, u64, usize)> {
        self.inner.append_batch(ctx, entries).await
    }

    async fn replay_from(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        from_sequence: u64,
    ) -> JournalResult<Vec<JournalEntry>> {
        self.inner.replay_from(ctx, actor_id, from_sequence).await
    }

    async fn truncate_to(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        sequence: u64,
    ) -> JournalResult<u64> {
        self.inner.truncate_to(ctx, actor_id, sequence).await
    }

    async fn get_stats(
        &self,
        ctx: &RequestContext,
        actor_id: Option<&str>,
    ) -> JournalResult<JournalStats> {
        self.inner.get_stats(ctx, actor_id).await
    }

    async fn flush(&self) -> JournalResult<()> {
        if self.fail_flush.load(Ordering::SeqCst) {
            return Err(JournalError::Storage("injected flush failure".to_string()));
        }
        self.inner.flush().await
    }
}

#[async_trait]
impl CheckpointStore for FaultyStorage {
    async fn get_latest_checkpoint(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
    ) -> JournalResult<Checkpoint> {
        self.inner.get_latest_checkpoint(ctx, actor_id).await
    }

    async fn save_checkpoint(
        &self,
        ctx: &RequestContext,
        checkpoint: &Checkpoint,
    ) -> JournalResult<()> {
        self.inner.save_checkpoint(ctx, checkpoint).await
    }

    async fn prune_checkpoints(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        retain: u32,
    ) -> JournalResult<u64> {
        self.inner.prune_checkpoints(ctx, actor_id, retain).await
    }
}

#[async_trait]
impl ScopedPurge for FaultyStorage {
    async fn purge_actor(&self, ctx: &RequestContext, actor_id: &str) -> JournalResult<u64> {
        self.inner.purge_actor(ctx, actor_id).await
    }

    async fn purge_namespace(&self, ctx: &RequestContext) -> JournalResult<u64> {
        self.inner.purge_namespace(ctx).await
    }
}

#[async_trait]
impl EventStore for FaultyStorage {
    async fn last_event_sequence(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
    ) -> JournalResult<u64> {
        self.inner.last_event_sequence(ctx, actor_id).await
    }

    async fn truncate_events_to(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        sequence: u64,
    ) -> JournalResult<u64> {
        self.inner.truncate_events_to(ctx, actor_id, sequence).await
    }

    async fn append_event(&self, ctx: &RequestContext, event: &ActorEvent) -> JournalResult<u64> {
        self.inner.append_event(ctx, event).await
    }

    async fn append_events_batch(
        &self,
        ctx: &RequestContext,
        events: &[ActorEvent],
    ) -> JournalResult<(u64, u64, usize)> {
        self.inner.append_events_batch(ctx, events).await
    }

    async fn replay_events_from(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        from_sequence: u64,
    ) -> JournalResult<Vec<ActorEvent>> {
        self.inner
            .replay_events_from(ctx, actor_id, from_sequence)
            .await
    }

    async fn replay_events_from_paginated(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        from_sequence: u64,
        page_request: &PageRequest,
    ) -> JournalResult<(Vec<ActorEvent>, PageResponse)> {
        self.inner
            .replay_events_from_paginated(ctx, actor_id, from_sequence, page_request)
            .await
    }

    async fn get_actor_history(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
    ) -> JournalResult<ActorHistory> {
        self.inner.get_actor_history(ctx, actor_id).await
    }

    async fn get_actor_history_paginated(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        page_request: &PageRequest,
    ) -> JournalResult<ActorHistory> {
        self.inner
            .get_actor_history_paginated(ctx, actor_id, page_request)
            .await
    }
}

#[async_trait]
impl ReminderStore for FaultyStorage {
    async fn register_reminder(
        &self,
        ctx: &RequestContext,
        reminder_state: &ReminderState,
    ) -> JournalResult<()> {
        self.inner.register_reminder(ctx, reminder_state).await
    }

    async fn unregister_reminder(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        reminder_name: &str,
    ) -> JournalResult<()> {
        self.inner
            .unregister_reminder(ctx, actor_id, reminder_name)
            .await
    }

    async fn unregister_reminder_if_matches(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        reminder_name: &str,
        expected_next_fire_ms: u64,
    ) -> JournalResult<bool> {
        self.inner
            .unregister_reminder_if_matches(ctx, actor_id, reminder_name, expected_next_fire_ms)
            .await
    }

    async fn load_reminders(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
    ) -> JournalResult<Vec<ReminderState>> {
        self.inner.load_reminders(ctx, actor_id).await
    }

    async fn update_reminder(
        &self,
        ctx: &RequestContext,
        reminder_state: &ReminderState,
    ) -> JournalResult<()> {
        self.inner.update_reminder(ctx, reminder_state).await
    }

    async fn claim_due_reminder(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        reminder_name: &str,
        expected_next_fire_ms: u64,
        new_next_fire_ms: u64,
    ) -> JournalResult<bool> {
        self.inner
            .claim_due_reminder(
                ctx,
                actor_id,
                reminder_name,
                expected_next_fire_ms,
                new_next_fire_ms,
            )
            .await
    }

    async fn update_reminder_if_matches(
        &self,
        ctx: &RequestContext,
        reminder_state: &ReminderState,
        expected_next_fire_ms: u64,
    ) -> JournalResult<bool> {
        self.inner
            .update_reminder_if_matches(ctx, reminder_state, expected_next_fire_ms)
            .await
    }

    async fn query_due_reminders(
        &self,
        before_time: SystemTime,
        limit: usize,
    ) -> JournalResult<Vec<ReminderState>> {
        self.inner.query_due_reminders(before_time, limit).await
    }
}
