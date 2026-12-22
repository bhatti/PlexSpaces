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

//! Backend-agnostic helpers shared by every `JournalStorage` implementation.
//!
//! ## Why
//! Page windows, history assembly, stats assembly, entry-type names and timestamp
//! conversions are pure logic. Keeping one copy here means SQLite, PostgreSQL and
//! DynamoDB cannot drift apart on pagination or statistics semantics.

use crate::{ActorEvent, ActorHistory, JournalEntry, JournalStats};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::common::v1::{PageRequest, PageResponse};
use plexspaces_proto::journaling::v1::journal_entry::Entry;
use plexspaces_proto::prost_types::Timestamp;
use plexspaces_service_traits::{JournalError, JournalResult};
use std::collections::HashMap;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

/// Tenant and namespace every journal record is stored under, taken from the caller's context.
///
/// ## Why
/// One place decides what scopes a journal operation, so no backend can forget the tenant or
/// accept an empty one (which would silently pool unauthenticated callers into one scope).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Scope<'a> {
    /// Owning tenant; never empty.
    pub tenant: &'a str,
    /// Namespace within the tenant; matched by equality only.
    pub namespace: &'a str,
}

impl<'a> Scope<'a> {
    /// The scope of `ctx`, or [`JournalError::Configuration`] when its tenant is empty.
    pub(crate) fn of(ctx: &'a RequestContext) -> JournalResult<Self> {
        if ctx.tenant_id().is_empty() {
            return Err(JournalError::Configuration(
                "journal operations require a non-empty tenant_id in the request context"
                    .to_string(),
            ));
        }
        Ok(Self {
            tenant: ctx.tenant_id(),
            namespace: ctx.namespace(),
        })
    }
}

/// Convert a `SystemTime` to Unix milliseconds (clamped to 0 before the epoch).
pub(crate) fn system_time_to_unix_ms(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

/// Unix milliseconds of a proto timestamp, `None` when the arithmetic would overflow `i64`.
fn timestamp_millis(t: &Timestamp) -> Option<i64> {
    t.seconds
        .checked_mul(1000)?
        .checked_add(i64::from(t.nanos / 1_000_000))
}

/// Convert an optional proto timestamp to Unix milliseconds; `None` means "now".
///
/// # Errors
/// [`JournalError::Configuration`] when the timestamp does not fit in milliseconds.
pub(crate) fn proto_timestamp_to_unix_ms(ts: &Option<Timestamp>) -> JournalResult<i64> {
    match ts {
        Some(t) => timestamp_millis(t).ok_or_else(|| {
            JournalError::Configuration(format!("timestamp {}s is out of range", t.seconds))
        }),
        None => Ok(system_time_to_unix_ms(SystemTime::now())),
    }
}

/// Convert Unix milliseconds to a proto timestamp.
pub(crate) fn unix_ms_to_proto_timestamp(ms: i64) -> Option<Timestamp> {
    Some(Timestamp {
        seconds: ms / 1000,
        nanos: ((ms % 1000) * 1_000_000) as i32,
    })
}

/// Name of the `oneof` variant carried by a journal entry (stored in `entry_type`).
pub(crate) fn entry_type_name(entry: &JournalEntry) -> &'static str {
    match &entry.entry {
        Some(Entry::MessageReceived(_)) => "MessageReceived",
        Some(Entry::MessageProcessed(_)) => "MessageProcessed",
        Some(Entry::StateChanged(_)) => "StateChanged",
        Some(Entry::SideEffectExecuted(_)) => "SideEffectExecuted",
        Some(Entry::TimerScheduled(_)) => "TimerScheduled",
        Some(Entry::TimerFired(_)) => "TimerFired",
        Some(Entry::PromiseCreated(_)) => "PromiseCreated",
        Some(Entry::PromiseResolved(_)) => "PromiseResolved",
        None => "Unknown",
    }
}

/// First and last sequence of a non-empty, input-ordered batch.
pub(crate) fn sequence_bounds(sequences: &[u64]) -> (u64, u64) {
    match (sequences.first(), sequences.last()) {
        (Some(first), Some(last)) => (*first, *last),
        _ => (0, 0),
    }
}

/// Skip/take window derived from a `PageRequest`.
///
/// `offset` is the number of events to skip (not a sequence number) and `limit` follows the
/// common page-size rule (0 is the default, capped at the maximum, negative is refused).
pub(crate) struct PageWindow {
    /// Events to skip.
    pub skip: i64,
    /// Events to return.
    pub size: i64,
}

impl PageWindow {
    /// Derive the window from a request.
    ///
    /// # Errors
    /// [`JournalError::Configuration`] when the offset or the limit is negative.
    pub(crate) fn from_request(request: &PageRequest) -> JournalResult<Self> {
        let (skip, size) = plexspaces_common::page_window(request.offset, request.limit)
            .map_err(|e| JournalError::Configuration(e.to_string()))?;
        Ok(Self {
            skip: skip as i64,
            size: size as i64,
        })
    }

    /// Turn `size + 1` fetched rows into the page and its response.
    ///
    /// Backends fetch one extra row so `has_next` needs no second query.
    pub(crate) fn finish<T>(&self, mut rows: Vec<T>) -> (Vec<T>, PageResponse) {
        let has_next = rows.len() > self.size as usize;
        rows.truncate(self.size as usize);
        let response = PageResponse {
            request_id: ulid::Ulid::new().to_string(),
            // The look-ahead page does not count the stream.
            total_size: 0,
            total_size_known: false,
            offset: (self.skip + rows.len() as i64) as i32,
            limit: self.size as i32,
            has_next,
        };
        (rows, response)
    }
}

/// Summary fields of an actor's event stream.
pub(crate) struct HistoryBounds {
    latest_sequence: u64,
    created_at: Option<Timestamp>,
    updated_at: Option<Timestamp>,
}

impl HistoryBounds {
    /// Build bounds from aggregate values (`MAX(sequence)`, `MIN/MAX(timestamp)` in ms).
    ///
    /// An empty stream has no sequence and no timestamps; they are not invented.
    pub(crate) fn from_aggregate(
        max_sequence: Option<i64>,
        min_ms: Option<i64>,
        max_ms: Option<i64>,
    ) -> Self {
        Self {
            latest_sequence: max_sequence.unwrap_or(0) as u64,
            created_at: min_ms.and_then(unix_ms_to_proto_timestamp),
            updated_at: max_ms.and_then(unix_ms_to_proto_timestamp),
        }
    }

    /// Build bounds from a complete, sequence-ordered event list.
    pub(crate) fn from_events(events: &[ActorEvent]) -> Self {
        let ms = |e: &ActorEvent| e.timestamp.as_ref().and_then(timestamp_millis);
        Self::from_aggregate(
            events.iter().map(|e| e.sequence as i64).max(),
            events.first().and_then(ms),
            events.last().and_then(ms),
        )
    }
}

/// Assemble an `ActorHistory` from a page of events and the stream bounds.
pub(crate) fn actor_history(
    actor_id: &str,
    events: Vec<ActorEvent>,
    bounds: HistoryBounds,
    page_response: Option<PageResponse>,
) -> ActorHistory {
    ActorHistory {
        actor_id: actor_id.to_string(),
        events,
        latest_sequence: bounds.latest_sequence,
        created_at: bounds.created_at,
        updated_at: bounds.updated_at,
        metadata: HashMap::new(),
        page_response,
    }
}

/// Journal entry count and timestamp range (ms) for one scope (an actor or everything).
pub(crate) struct EntryRange {
    /// Number of entries.
    pub count: u64,
    /// Oldest entry timestamp in ms, if any entries exist.
    pub oldest_ms: Option<i64>,
    /// Newest entry timestamp in ms, if any entries exist.
    pub newest_ms: Option<i64>,
}

/// Assemble `JournalStats` from the per-scope aggregates a backend gathered.
pub(crate) fn journal_stats(
    range: EntryRange,
    total_checkpoints: u64,
    entries_by_actor: HashMap<String, u64>,
) -> JournalStats {
    JournalStats {
        total_entries: range.count,
        total_checkpoints,
        storage_bytes: 0,
        entries_by_actor,
        oldest_entry: range.oldest_ms.and_then(unix_ms_to_proto_timestamp),
        newest_entry: range.newest_ms.and_then(unix_ms_to_proto_timestamp),
    }
}
