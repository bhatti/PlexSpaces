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

//! Unit tests for the backend-agnostic storage helpers.
//!
//! Why: pagination, history and stats semantics are shared by every backend, so they
//! are pinned here once instead of per backend.

use super::support::*;
use crate::{ActorEvent, JournalEntry};
use plexspaces_proto::common::v1::PageRequest;
use plexspaces_proto::prost_types::Timestamp;
use plexspaces_service_traits::JournalError;
use std::collections::HashMap;

fn event(sequence: u64, seconds: i64) -> ActorEvent {
    ActorEvent {
        id: format!("e{sequence}"),
        actor_id: "a".to_string(),
        sequence,
        event_type: "t".to_string(),
        event_data: vec![],
        timestamp: Some(Timestamp { seconds, nanos: 0 }),
        caused_by: String::new(),
        metadata: HashMap::new(),
    }
}

fn request(offset: i32, limit: i32) -> PageRequest {
    PageRequest {
        offset,
        limit,
        ..Default::default()
    }
}

#[test]
fn page_window_defaults_and_clamps_the_limit() {
    let w = PageWindow::from_request(&request(0, 0)).unwrap();
    assert_eq!(
        (w.skip, w.size),
        (0, plexspaces_common::DEFAULT_PAGE_SIZE as i64)
    );
    let w = PageWindow::from_request(&request(0, 7)).unwrap();
    assert_eq!(w.size, 7);
    let w = PageWindow::from_request(&request(3, 5000)).unwrap();
    assert_eq!(
        (w.skip, w.size),
        (3, plexspaces_common::MAX_PAGE_SIZE as i64)
    );
}

#[test]
fn page_window_rejects_a_negative_offset_or_limit() {
    assert!(matches!(
        PageWindow::from_request(&request(-5, 0)),
        Err(JournalError::Configuration(m)) if m == "page offset must not be negative (got -5)"
    ));
    assert!(matches!(
        PageWindow::from_request(&request(0, -1)),
        Err(JournalError::Configuration(m)) if m == "page size must not be negative (got -1)"
    ));
}

#[test]
fn page_window_finish_reports_next_offset_and_has_next() {
    let events: Vec<ActorEvent> = (1..=5).map(|s| event(s, s as i64)).collect();
    // Backends fetch size + 1 rows after skipping `offset`.
    let (page, resp) = PageWindow::from_request(&request(1, 2))
        .unwrap()
        .finish(events[1..4].to_vec());
    assert_eq!(
        page.iter().map(|e| e.sequence).collect::<Vec<_>>(),
        vec![2, 3]
    );
    assert!(resp.has_next);
    assert_eq!((resp.offset, resp.limit), (3, 2));

    let (page, resp) = PageWindow::from_request(&request(3, 10))
        .unwrap()
        .finish(events[3..].to_vec());
    assert_eq!(page.len(), 2);
    assert!(!resp.has_next);
    assert_eq!(resp.offset, 5);
}

#[test]
fn history_bounds_from_events_uses_first_and_last_timestamps() {
    let events = vec![event(1, 10), event(2, 20), event(7, 30)];
    let history = actor_history(
        "a",
        events.clone(),
        HistoryBounds::from_events(&events),
        None,
    );
    assert_eq!(history.latest_sequence, 7);
    assert_eq!(history.created_at.unwrap().seconds, 10);
    assert_eq!(history.updated_at.unwrap().seconds, 30);
    assert!(history.page_response.is_none());
}

#[test]
fn history_bounds_of_empty_stream_carry_no_timestamps() {
    let history = actor_history("a", vec![], HistoryBounds::from_events(&[]), None);
    assert_eq!(history.latest_sequence, 0);
    assert!(history.created_at.is_none() && history.updated_at.is_none());
}

#[test]
fn sequence_bounds_follow_input_order() {
    assert_eq!(sequence_bounds(&[4, 5, 9]), (4, 9));
    assert_eq!(sequence_bounds(&[]), (0, 0));
}

#[test]
fn entry_type_name_covers_unset_entry() {
    assert_eq!(entry_type_name(&JournalEntry::default()), "Unknown");
}

#[test]
fn journal_stats_converts_ms_to_timestamps() {
    let stats = journal_stats(
        EntryRange {
            count: 2,
            oldest_ms: Some(1500),
            newest_ms: None,
        },
        3,
        HashMap::from([("a".to_string(), 2)]),
    );
    assert_eq!((stats.total_entries, stats.total_checkpoints), (2, 3));
    let oldest = stats.oldest_entry.unwrap();
    assert_eq!((oldest.seconds, oldest.nanos), (1, 500_000_000));
    assert!(stats.newest_entry.is_none());
}

#[test]
fn proto_timestamp_round_trips_through_ms() {
    let ts = Some(Timestamp {
        seconds: 12,
        nanos: 345_000_000,
    });
    let ms = proto_timestamp_to_unix_ms(&ts).unwrap();
    assert_eq!(ms, 12_345);
    assert_eq!(unix_ms_to_proto_timestamp(ms), ts);
}

#[test]
fn proto_timestamp_beyond_the_millisecond_range_is_an_error_not_a_wrap() {
    let ts = Some(Timestamp {
        seconds: i64::MAX,
        nanos: 0,
    });
    assert!(matches!(
        proto_timestamp_to_unix_ms(&ts),
        Err(JournalError::Configuration(_))
    ));
}
