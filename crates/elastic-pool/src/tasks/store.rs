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

//! Task records in the key-value store: a read model written only by the claim holder.
//!
//! Keys (inside the caller's tenant and namespace, so one scope never sees another's):
//! `tasks/rec/<task_id>` the record, `tasks/cancel/<task_id>` a cancel tombstone,
//! `tasks/idem/<queue>/<key>` the task id of an idempotent submit.

use plexspaces_common::keyvalue_store::KeyValueStore;
use plexspaces_common::task_service::TaskServiceError;
use plexspaces_common::RequestContext;
use plexspaces_proto::tasks::v1::{TaskRecord, TaskStatus};
use prost::Message as _;
use std::sync::Arc;
use std::time::Duration;

const RECORD_PREFIX: &str = "tasks/rec/";
const CANCEL_PREFIX: &str = "tasks/cancel/";
const IDEM_PREFIX: &str = "tasks/idem/";
/// A tombstone outlives any plausible queue wait; the claim holder reads it before dispatch.
const TOMBSTONE_TTL: Duration = Duration::from_secs(7 * 24 * 3600);

pub(super) struct TaskStore {
    kv: Arc<dyn KeyValueStore>,
}

fn unavailable(e: impl std::fmt::Display) -> TaskServiceError {
    TaskServiceError::StoreUnavailable(e.to_string())
}

impl TaskStore {
    pub(super) fn new(kv: Arc<dyn KeyValueStore>) -> Self {
        Self { kv }
    }

    /// Store a PENDING record: no TTL, because a pending task's record must outlive its queue wait.
    pub(super) async fn put_pending(
        &self,
        ctx: &RequestContext,
        record: &TaskRecord,
    ) -> Result<(), TaskServiceError> {
        self.put(ctx, record, None).await
    }

    /// Store `record`; `ttl` is set only for a terminal record.
    pub(super) async fn put(
        &self,
        ctx: &RequestContext,
        record: &TaskRecord,
        ttl: Option<Duration>,
    ) -> Result<(), TaskServiceError> {
        let key = format!("{RECORD_PREFIX}{}", record.task_id);
        let value = record.encode_to_vec();
        match ttl {
            Some(ttl) => self.kv.put_with_ttl(ctx, &key, value, ttl).await,
            None => self.kv.put(ctx, &key, value).await,
        }
        .map_err(unavailable)
    }

    /// The stored record, without the cancel overlay.
    pub(super) async fn get_raw(
        &self,
        ctx: &RequestContext,
        task_id: &str,
    ) -> Result<Option<TaskRecord>, TaskServiceError> {
        let Some(bytes) = self
            .kv
            .get(ctx, &format!("{RECORD_PREFIX}{task_id}"))
            .await
            .map_err(unavailable)?
        else {
            return Ok(None);
        };
        TaskRecord::decode(bytes.as_slice())
            .map(Some)
            .map_err(unavailable)
    }

    /// The record as the caller sees it: a PENDING task with a cancel tombstone reads CANCELLED.
    pub(super) async fn get(
        &self,
        ctx: &RequestContext,
        task_id: &str,
    ) -> Result<TaskRecord, TaskServiceError> {
        let mut record = self
            .get_raw(ctx, task_id)
            .await?
            .ok_or(TaskServiceError::NotFound)?;
        if record.status == TaskStatus::TaskStatusPending as i32
            && self.is_cancelled(ctx, task_id).await?
        {
            record.status = TaskStatus::TaskStatusCancelled as i32;
        }
        Ok(record)
    }

    /// The TTL the stored record carries; `None` for no TTL or no record (tests).
    #[cfg(test)]
    pub(super) async fn ttl_of(&self, ctx: &RequestContext, task_id: &str) -> Option<Duration> {
        self.kv
            .get_ttl(ctx, &format!("{RECORD_PREFIX}{task_id}"))
            .await
            .ok()
            .flatten()
    }

    /// Remove a record that was never enqueued; failures are logged, not returned.
    pub(super) async fn delete(&self, ctx: &RequestContext, task_id: &str) {
        if let Err(e) = self
            .kv
            .delete(ctx, &format!("{RECORD_PREFIX}{task_id}"))
            .await
        {
            tracing::warn!(task_id, error = %e, "tasks: could not remove an orphan record");
        }
    }

    pub(super) async fn cancel(
        &self,
        ctx: &RequestContext,
        task_id: &str,
    ) -> Result<(), TaskServiceError> {
        self.kv
            .put_with_ttl(
                ctx,
                &format!("{CANCEL_PREFIX}{task_id}"),
                vec![1],
                TOMBSTONE_TTL,
            )
            .await
            .map_err(unavailable)
    }

    pub(super) async fn is_cancelled(
        &self,
        ctx: &RequestContext,
        task_id: &str,
    ) -> Result<bool, TaskServiceError> {
        self.kv
            .exists(ctx, &format!("{CANCEL_PREFIX}{task_id}"))
            .await
            .map_err(unavailable)
    }

    /// The task a repeated submit with `key` resolves to, if any.
    pub(super) async fn task_for_key(
        &self,
        ctx: &RequestContext,
        queue: &str,
        key: &str,
    ) -> Result<Option<String>, TaskServiceError> {
        let value = self
            .kv
            .get(ctx, &format!("{IDEM_PREFIX}{queue}/{key}"))
            .await
            .map_err(unavailable)?;
        Ok(value.and_then(|v| String::from_utf8(v).ok()))
    }

    pub(super) async fn remember_key(
        &self,
        ctx: &RequestContext,
        queue: &str,
        key: &str,
        task_id: &str,
        ttl: Duration,
    ) -> Result<(), TaskServiceError> {
        self.kv
            .put_with_ttl(
                ctx,
                &format!("{IDEM_PREFIX}{queue}/{key}"),
                task_id.as_bytes().to_vec(),
                ttl,
            )
            .await
            .map_err(unavailable)
    }

    /// The scope's tasks in id (= submission) order, `offset..offset+limit` of those matching
    /// `status`; the second value says whether more follow. Reads every key of the scope's prefix
    /// (the store lists by prefix only) and loads records until the page is full.
    pub(super) async fn list(
        &self,
        ctx: &RequestContext,
        offset: usize,
        limit: usize,
        status: Option<TaskStatus>,
    ) -> Result<(Vec<TaskRecord>, bool), TaskServiceError> {
        let wanted = status.map(|s| s as i32);
        let mut keys = self
            .kv
            .list_keys(ctx, RECORD_PREFIX)
            .await
            .map_err(unavailable)?;
        keys.sort();
        let mut page = Vec::with_capacity(limit);
        let mut skipped = 0;
        for key in keys {
            let Some(task_id) = key.strip_prefix(RECORD_PREFIX) else {
                continue;
            };
            // A record can expire between the listing and the read.
            let Ok(record) = self.get(ctx, task_id).await else {
                continue;
            };
            if wanted.is_some_and(|code| record.status != code) {
                continue;
            }
            if skipped < offset {
                skipped += 1;
            } else if page.len() < limit {
                page.push(record);
            } else {
                return Ok((page, true));
            }
        }
        Ok((page, false))
    }
}
