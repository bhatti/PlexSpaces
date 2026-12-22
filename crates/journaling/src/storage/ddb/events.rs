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

//! Actor event rows: append, replay, paging and history.
//!
//! ## Why
//! Event sourcing rebuilds state from the event stream. Paging keeps the SQL backends'
//! skip/limit meaning (`offset` = events to skip), but a page is a bounded key-range query:
//! the skipped rows are walked with a keys-only query that stops at the offset, and only the
//! requested page of payloads is read. Nothing re-reads the whole stream.

use super::append::AppendRow;
use super::items::{
    collect_limited, collect_pages, decode_message, ensure_fits, key_item, number_of, put_message,
    put_number, put_string, sdk_err, sequence_key, sequence_of, timestamp_ms, ActorKey, Item,
    EVENT_PREFIX,
};
use super::DynamoDBJournalStorage;
use crate::storage::support::{actor_history, sequence_bounds, HistoryBounds, PageWindow, Scope};
use crate::{ActorEvent, ActorHistory};
use aws_sdk_dynamodb::operation::query::builders::QueryFluentBuilder;
use aws_sdk_dynamodb::types::AttributeValue;
use plexspaces_proto::common::v1::{PageRequest, PageResponse};
use plexspaces_service_traits::JournalResult;

impl AppendRow for ActorEvent {
    const PREFIX: &'static str = EVENT_PREFIX;

    fn actor_id(&self) -> &str {
        &self.actor_id
    }

    fn sequence(&self) -> u64 {
        self.sequence
    }

    /// The encoded payload keeps the sequence the caller supplied (possibly 0); readers take the
    /// real one from the sort key.
    fn item(&self, scope: Scope<'_>, sequence: u64) -> JournalResult<Item> {
        let key = ActorKey::new(scope, &self.actor_id);
        let mut item = key_item(&key, sequence_key(EVENT_PREFIX, sequence));
        put_string(&mut item, "event_type", self.event_type.clone());
        put_message(&mut item, "event_data", self)?;
        put_number(&mut item, "ts_ms", timestamp_ms(&self.timestamp)?);
        ensure_fits(&item, "actor event")?;
        Ok(item)
    }
}

fn event_of(item: &Item) -> JournalResult<ActorEvent> {
    let mut event: ActorEvent = decode_message(item, "event_data")?;
    event.sequence = sequence_of(item, EVENT_PREFIX)?;
    Ok(event)
}

impl DynamoDBJournalStorage {
    fn events_from(&self, key: &ActorKey<'_>, from_sequence: u64) -> QueryFluentBuilder {
        self.sequence_range(
            &self.tables.events,
            key,
            EVENT_PREFIX,
            from_sequence,
            u64::MAX,
        )
    }

    /// Sequence of the newest event row, 0 when there is none.
    pub(super) async fn last_event_sequence_of(&self, key: &ActorKey<'_>) -> JournalResult<u64> {
        self.last_sequence::<ActorEvent>(&self.tables.events, key)
            .await
    }

    /// Delete events with sequence <= `sequence`; returns the number deleted.
    pub(super) async fn delete_events_through(
        &self,
        key: &ActorKey<'_>,
        sequence: u64,
    ) -> JournalResult<u64> {
        let query = self
            .sequence_range(&self.tables.events, key, EVENT_PREFIX, 0, sequence)
            .projection_expression("sk");
        self.delete_matching(&self.tables.events, &key.pk, query)
            .await
    }

    /// Store one event and return its sequence.
    pub(super) async fn put_event(
        &self,
        scope: Scope<'_>,
        event: &ActorEvent,
    ) -> JournalResult<u64> {
        let sequences = self
            .append_rows(&self.tables.events, scope, std::slice::from_ref(event))
            .await?;
        Ok(sequences[0])
    }

    /// Store a batch atomically; returns (first, last, count).
    pub(super) async fn put_events(
        &self,
        scope: Scope<'_>,
        events: &[ActorEvent],
    ) -> JournalResult<(u64, u64, usize)> {
        if events.is_empty() {
            return Ok((0, 0, 0));
        }
        let sequences = self.append_rows(&self.tables.events, scope, events).await?;
        let (first, last) = sequence_bounds(&sequences);
        Ok((first, last, sequences.len()))
    }

    /// Events with sequence >= `from_sequence`, ascending.
    pub(super) async fn read_events(
        &self,
        key: &ActorKey<'_>,
        from_sequence: u64,
    ) -> JournalResult<Vec<ActorEvent>> {
        collect_pages(self.events_from(key, from_sequence))
            .await?
            .iter()
            .map(event_of)
            .collect()
    }

    /// One page of events with sequence >= `from_sequence`.
    pub(super) async fn read_events_page(
        &self,
        key: &ActorKey<'_>,
        from_sequence: u64,
        page_request: &PageRequest,
    ) -> JournalResult<(Vec<ActorEvent>, PageResponse)> {
        let window = PageWindow::from_request(page_request)?;
        let query = self.events_from(key, from_sequence);
        let events = match self
            .key_after_skipping(&query, key, window.skip as usize)
            .await?
        {
            Skipped::Exhausted => Vec::new(),
            Skipped::Nothing => decode_page(query, &window, None).await?,
            Skipped::After(key) => decode_page(query, &window, Some(key)).await?,
        };
        Ok(window.finish(events))
    }

    /// Complete event history.
    pub(super) async fn read_history(&self, key: &ActorKey<'_>) -> JournalResult<ActorHistory> {
        let events = self.read_events(key, 0).await?;
        let bounds = HistoryBounds::from_events(&events);
        Ok(actor_history(key.actor_id, events, bounds, None))
    }

    /// One page of history; bounds describe the whole stream.
    pub(super) async fn read_history_page(
        &self,
        key: &ActorKey<'_>,
        page_request: &PageRequest,
    ) -> JournalResult<ActorHistory> {
        let bounds = self.history_bounds(key).await?;
        let (events, page) = self.read_events_page(key, 0, page_request).await?;
        Ok(actor_history(key.actor_id, events, bounds, Some(page)))
    }

    /// Stream bounds from the first and last event rows only.
    async fn history_bounds(&self, key: &ActorKey<'_>) -> JournalResult<HistoryBounds> {
        let edge = |forward: bool| {
            self.events_from(key, 0)
                .scan_index_forward(forward)
                .limit(1)
                .projection_expression("sk, ts_ms")
        };
        let first = edge(true).send().await.map_err(sdk_err("query"))?;
        let last = edge(false).send().await.map_err(sdk_err("query"))?;
        let (Some(first), Some(last)) = (first.items().first(), last.items().first()) else {
            return Ok(HistoryBounds::from_aggregate(None, None, None));
        };
        Ok(HistoryBounds::from_aggregate(
            Some(sequence_of(last, EVENT_PREFIX)? as i64),
            number_of(first, "ts_ms"),
            number_of(last, "ts_ms"),
        ))
    }

    /// Where a page starting after `skip` rows of `query` begins.
    async fn key_after_skipping(
        &self,
        query: &QueryFluentBuilder,
        key: &ActorKey<'_>,
        skip: usize,
    ) -> JournalResult<Skipped> {
        if skip == 0 {
            return Ok(Skipped::Nothing);
        }
        let keys = query.clone().projection_expression("sk");
        let walked = collect_limited(keys, skip, None).await?;
        Ok(match walked.last() {
            Some(last) if walked.len() == skip => Skipped::After(Item::from([
                ("pk".to_string(), AttributeValue::S(key.pk.clone())),
                ("sk".to_string(), last["sk"].clone()),
            ])),
            _ => Skipped::Exhausted,
        })
    }
}

/// Outcome of walking past the rows a page skips.
enum Skipped {
    /// Nothing to skip: read from the start of the range.
    Nothing,
    /// Read after this key.
    After(Item),
    /// Fewer rows than the offset: the page is empty.
    Exhausted,
}

/// The `size + 1` rows after `start` (the extra row tells `has_next`), decoded.
async fn decode_page(
    query: QueryFluentBuilder,
    window: &PageWindow,
    start: Option<Item>,
) -> JournalResult<Vec<ActorEvent>> {
    collect_limited(query, window.size as usize + 1, start)
        .await?
        .iter()
        .map(event_of)
        .collect()
}
