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

//! Reminder rows and the due-time index.
//!
//! ## Why
//! Reminders must survive restarts and be found by fire time across all actors. The fire time
//! lives in one place, the numeric `next_fire_ms` attribute (Unix milliseconds); the stored
//! `reminder_data` message omits it, so a lease claim is a single `UpdateItem` of that attribute
//! rather than a read and a rewrite of the whole item. Active reminders also carry `due_bucket`, a
//! stable hash of the actor id modulo [`DUE_BUCKETS`]; the global secondary index is keyed
//! `(due_bucket, next_fire_ms)`. The bucket spreads the index writes over several partitions
//! instead of one hot key, and because inactive or unscheduled reminders have no `due_bucket` they
//! are absent from the (sparse) index. A due query reads the buckets and merges.
//!
//! ## Bounded polls
//! One poll fetches at most `limit` reminders and [`DUE_POLL_BYTES`] of item data. Buckets are
//! read in rounds of `ceil(limit / DUE_BUCKETS)` items each, so a bucket holding every due
//! reminder is still drained, one round at a time, until the limit or the byte budget is reached.

use super::items::{
    collect_pages, condition_failed, decode_message, ensure_fits, item_bytes, key_item, number_of,
    put_message, put_number, put_string, sdk_err, ActorKey, Item, REMINDER_PREFIX,
};
use super::tables::DUE_INDEX;
use super::DynamoDBJournalStorage;
use crate::fire_time::validate_fire_time;
use crate::storage::support::{unix_ms_to_proto_timestamp, Scope};
use aws_sdk_dynamodb::types::AttributeValue;
use plexspaces_common::stable_bucket;
use plexspaces_proto::timer::v1::ReminderState;
use plexspaces_service_traits::{JournalError, JournalResult};
use std::time::{SystemTime, UNIX_EPOCH};

/// Partitions of the due index.
pub(super) const DUE_BUCKETS: u64 = 8;

/// Most item bytes one due poll fetches; reminders beyond it stay due for the next poll.
const DUE_POLL_BYTES: usize = 8 * 1024 * 1024;

/// Build the item stored for `state` under `scope`; it must carry a registration, and one that
/// names a scope must name this one.
pub(super) fn reminder_item(scope: Scope<'_>, state: &ReminderState) -> JournalResult<Item> {
    let registration = state
        .registration
        .as_ref()
        .ok_or_else(|| JournalError::Storage("ReminderState missing registration".to_string()))?;
    if (!registration.tenant_id.is_empty() && registration.tenant_id != scope.tenant)
        || (!registration.namespace.is_empty() && registration.namespace != scope.namespace)
    {
        return Err(JournalError::Configuration(
            "reminder registration scope differs from the request context".to_string(),
        ));
    }
    let next_fire_ms = state
        .next_fire_time
        .as_ref()
        .map(validate_fire_time)
        .transpose()?;
    let key = ActorKey::new(scope, &registration.actor_id);
    let mut item = key_item(
        &key,
        format!("{REMINDER_PREFIX}{}", registration.reminder_name),
    );
    put_string(
        &mut item,
        "reminder_name",
        registration.reminder_name.clone(),
    );
    // The fire time and the attempt counter are attributes alone, so a lease claim can update
    // them atomically without rewriting the message and the copies can never disagree.
    let stored = ReminderState {
        next_fire_time: None,
        delivery_attempts: 0,
        ..state.clone()
    };
    put_message(&mut item, "reminder_data", &stored)?;
    put_number(
        &mut item,
        "delivery_attempts",
        i64::from(state.delivery_attempts),
    );
    if let Some(ms) = next_fire_ms {
        put_number(&mut item, "next_fire_ms", ms);
        if state.is_active {
            put_number(
                &mut item,
                "due_bucket",
                stable_bucket(&registration.actor_id, DUE_BUCKETS),
            );
        }
    }
    ensure_fits(&item, "reminder")?;
    Ok(item)
}

/// Decode a stored reminder; its registration is stamped with the scope the row was stored under
/// and its fire time comes from the `next_fire_ms` attribute.
fn decode_reminder(item: &Item) -> JournalResult<ReminderState> {
    let mut state: ReminderState = decode_message(item, "reminder_data")?;
    let text = |name: &str| {
        item.get(name)
            .and_then(|v| v.as_s().ok())
            .cloned()
            .ok_or_else(|| JournalError::Serialization(format!("stored reminder has no {name}")))
    };
    if let Some(registration) = state.registration.as_mut() {
        registration.tenant_id = text("tenant_id")?;
        registration.namespace = text("namespace")?;
    }
    state.next_fire_time = number_of(item, "next_fire_ms").and_then(unix_ms_to_proto_timestamp);
    state.delivery_attempts = number_of(item, "delivery_attempts")
        .and_then(|attempts| u32::try_from(attempts).ok())
        .unwrap_or_default();
    Ok(state)
}

fn reminder_key(key: &ActorKey<'_>, reminder_name: &str) -> [(&'static str, AttributeValue); 2] {
    [
        ("pk", AttributeValue::S(key.pk.clone())),
        (
            "sk",
            AttributeValue::S(format!("{REMINDER_PREFIX}{reminder_name}")),
        ),
    ]
}

/// A caller-supplied fire time as the stored number; one beyond `i64` is an error here exactly as
/// it is in the SQL backends, never a lookup that silently matches nothing.
fn checked_ms(ms: u64) -> JournalResult<i64> {
    i64::try_from(ms)
        .map_err(|_| JournalError::Configuration(format!("fire time {ms} ms is out of range")))
}

/// Condition shared by every compare-and-set: the reminder is still active (it has a
/// `due_bucket`) and scheduled at exactly `:expected`.
const DUE_AT_CONDITION: &str = "attribute_exists(due_bucket) AND next_fire_ms = :expected";

impl DynamoDBJournalStorage {
    /// Insert or overwrite a reminder.
    pub(super) async fn put_reminder(
        &self,
        scope: Scope<'_>,
        state: &ReminderState,
    ) -> JournalResult<()> {
        self.put_item(&self.tables.reminders, reminder_item(scope, state)?)
            .await
    }

    /// Replace a reminder that exists; an unregistered one stays gone (like a SQL `UPDATE`).
    pub(super) async fn replace_reminder(
        &self,
        scope: Scope<'_>,
        state: &ReminderState,
    ) -> JournalResult<()> {
        let result = self
            .client
            .put_item()
            .table_name(&self.tables.reminders)
            .set_item(Some(reminder_item(scope, state)?))
            .condition_expression("attribute_exists(pk)")
            .send()
            .await;
        match result {
            Ok(_) => Ok(()),
            Err(e) if condition_failed(&e) => Ok(()),
            Err(e) => Err(sdk_err("put_item")(e)),
        }
    }

    /// Delete a reminder.
    pub(super) async fn delete_reminder(
        &self,
        key: &ActorKey<'_>,
        reminder_name: &str,
    ) -> JournalResult<()> {
        let [pk, sk] = reminder_key(key, reminder_name);
        self.client
            .delete_item()
            .table_name(&self.tables.reminders)
            .key(pk.0, pk.1)
            .key(sk.0, sk.1)
            .send()
            .await
            .map(|_| ())
            .map_err(sdk_err("delete_item"))
    }

    /// Write `state` only while the reminder is still active and scheduled at exactly
    /// `expected_next_fire_ms`: the compare-and-set behind both lease claim and advance.
    pub(super) async fn put_reminder_if_due_at(
        &self,
        scope: Scope<'_>,
        state: &ReminderState,
        expected_next_fire_ms: u64,
    ) -> JournalResult<bool> {
        let expected = checked_ms(expected_next_fire_ms)?;
        let result = self
            .client
            .put_item()
            .table_name(&self.tables.reminders)
            .set_item(Some(reminder_item(scope, state)?))
            .condition_expression(DUE_AT_CONDITION)
            .expression_attribute_values(":expected", AttributeValue::N(expected.to_string()))
            .send()
            .await;
        match result {
            Ok(_) => Ok(true),
            Err(e) if condition_failed(&e) => Ok(false),
            Err(e) => Err(sdk_err("put_item (CAS)")(e)),
        }
    }

    /// Move a due reminder's fire time to `new_next_fire_ms` and count one delivery attempt if it
    /// is still active and at `expected_next_fire_ms`: one conditional `UpdateItem` of the
    /// `next_fire_ms` and `delivery_attempts` attributes.
    pub(super) async fn claim_reminder(
        &self,
        key: &ActorKey<'_>,
        reminder_name: &str,
        expected_next_fire_ms: u64,
        new_next_fire_ms: u64,
    ) -> JournalResult<bool> {
        let new_ms = checked_ms(new_next_fire_ms)?;
        let expected_ms = checked_ms(expected_next_fire_ms)?;
        let [pk, sk] = reminder_key(key, reminder_name);
        let result = self
            .client
            .update_item()
            .table_name(&self.tables.reminders)
            .key(pk.0, pk.1)
            .key(sk.0, sk.1)
            .update_expression("SET next_fire_ms = :new ADD delivery_attempts :one")
            .condition_expression(DUE_AT_CONDITION)
            .expression_attribute_values(":new", AttributeValue::N(new_ms.to_string()))
            .expression_attribute_values(":one", AttributeValue::N("1".to_string()))
            .expression_attribute_values(":expected", AttributeValue::N(expected_ms.to_string()))
            .send()
            .await;
        match result {
            Ok(_) => Ok(true),
            Err(e) if condition_failed(&e) => Ok(false),
            Err(e) => Err(sdk_err("update_item (CAS)")(e)),
        }
    }

    /// Delete only while the reminder is active and its stored fire time (milliseconds) still
    /// equals the expected one.
    pub(super) async fn delete_reminder_if_due_at(
        &self,
        key: &ActorKey<'_>,
        reminder_name: &str,
        expected_next_fire_ms: u64,
    ) -> JournalResult<bool> {
        let expected = checked_ms(expected_next_fire_ms)?;
        let [pk, sk] = reminder_key(key, reminder_name);
        let result = self
            .client
            .delete_item()
            .table_name(&self.tables.reminders)
            .key(pk.0, pk.1)
            .key(sk.0, sk.1)
            .condition_expression(DUE_AT_CONDITION)
            .expression_attribute_values(":expected", AttributeValue::N(expected.to_string()))
            .send()
            .await;
        match result {
            Ok(_) => Ok(true),
            Err(e) if condition_failed(&e) => Ok(false),
            Err(e) => Err(sdk_err("delete_item (CAS)")(e)),
        }
    }

    /// Active reminders of one actor.
    pub(super) async fn read_active_reminders(
        &self,
        key: &ActorKey<'_>,
    ) -> JournalResult<Vec<ReminderState>> {
        let items =
            collect_pages(self.rows_with_prefix(&self.tables.reminders, key, REMINDER_PREFIX))
                .await?;
        let mut active = Vec::new();
        for item in &items {
            let state = decode_reminder(item)?;
            if state.is_active {
                active.push(state);
            }
        }
        Ok(active)
    }

    /// Up to `limit` active reminders due at or before `before_time`, earliest first (every scope:
    /// the node-wide dispatcher scan), within [`DUE_POLL_BYTES`] of item data.
    pub(super) async fn read_due_reminders(
        &self,
        before_time: SystemTime,
        limit: usize,
    ) -> JournalResult<Vec<ReminderState>> {
        let before = before_time
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let round_size = i32::try_from(limit.div_ceil(DUE_BUCKETS as usize))
            .unwrap_or(i32::MAX)
            .max(1);
        // Buckets with more due reminders than one round returned, with where to resume.
        let mut open: Vec<(u64, Option<Item>)> =
            (0..DUE_BUCKETS).map(|bucket| (bucket, None)).collect();
        let mut due: Vec<(i64, ReminderState)> = Vec::new();
        let mut bytes = 0;
        while !open.is_empty() && due.len() < limit && bytes < DUE_POLL_BYTES {
            let mut round = tokio::task::JoinSet::new();
            for (bucket, start) in std::mem::take(&mut open) {
                let query = self
                    .client
                    .query()
                    .table_name(&self.tables.reminders)
                    .index_name(DUE_INDEX)
                    .key_condition_expression("due_bucket = :bucket AND next_fire_ms <= :before")
                    .expression_attribute_values(":bucket", AttributeValue::N(bucket.to_string()))
                    .expression_attribute_values(":before", AttributeValue::N(before.to_string()))
                    .limit(round_size)
                    .set_exclusive_start_key(start);
                round.spawn(async move { (bucket, query.send().await) });
            }
            while let Some(answered) = round.join_next().await {
                let (bucket, page) = answered.map_err(|e| {
                    JournalError::Storage(format!("due-reminder query task failed: {e}"))
                })?;
                let page = page.map_err(sdk_err("query"))?;
                for item in page.items() {
                    bytes += item_bytes(item);
                    // An undecodable row must not hide the healthy reminders behind it.
                    match decode_reminder(item) {
                        Ok(state) => {
                            due.push((number_of(item, "next_fire_ms").unwrap_or(i64::MAX), state))
                        }
                        Err(error) => {
                            tracing::error!(%error, "Skipping undecodable stored reminder")
                        }
                    }
                }
                if let Some(resume) = page.last_evaluated_key() {
                    open.push((bucket, Some(resume.clone())));
                }
            }
        }
        due.sort_by_key(|(fire_ms, _)| *fire_ms);
        due.truncate(limit);
        Ok(due.into_iter().map(|(_, state)| state).collect())
    }
}
