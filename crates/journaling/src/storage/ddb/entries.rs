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

//! Journal entry rows: append, replay and truncation.
//!
//! ## Why
//! Entries are the durable log DurabilityFacet replays after a restart. Sort keys carry the
//! zero-padded sequence, so a replay is one key-range query and a truncation deletes a key
//! range, with no client-side sorting or filtering.

use super::append::AppendRow;
use super::items::{
    collect_pages, decode_message, ensure_fits, key_item, put_message, put_number, put_string,
    sequence_key, sequence_of, timestamp_ms, ActorKey, Item, ENTRY_PREFIX,
};
use super::DynamoDBJournalStorage;
use crate::storage::support::{entry_type_name, sequence_bounds, Scope};
use crate::JournalEntry;
use plexspaces_service_traits::JournalResult;

impl AppendRow for JournalEntry {
    const PREFIX: &'static str = ENTRY_PREFIX;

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
        let mut item = key_item(&key, sequence_key(ENTRY_PREFIX, sequence));
        put_message(&mut item, "entry_data", self)?;
        put_number(&mut item, "ts_ms", timestamp_ms(&self.timestamp)?);
        put_string(&mut item, "entry_type", entry_type_name(self));
        ensure_fits(&item, "journal entry")?;
        Ok(item)
    }
}

impl DynamoDBJournalStorage {
    /// Store one entry and return its sequence.
    pub(super) async fn put_entry(
        &self,
        scope: Scope<'_>,
        entry: &JournalEntry,
    ) -> JournalResult<u64> {
        let sequences = self
            .append_rows(&self.tables.entries, scope, std::slice::from_ref(entry))
            .await?;
        Ok(sequences[0])
    }

    /// Store a batch atomically; returns (first, last, count).
    pub(super) async fn put_entries(
        &self,
        scope: Scope<'_>,
        entries: &[JournalEntry],
    ) -> JournalResult<(u64, u64, usize)> {
        if entries.is_empty() {
            return Ok((0, 0, 0));
        }
        let sequences = self
            .append_rows(&self.tables.entries, scope, entries)
            .await?;
        let (first, last) = sequence_bounds(&sequences);
        Ok((first, last, sequences.len()))
    }

    /// Entries with sequence >= `from_sequence`, ascending.
    pub(super) async fn read_entries(
        &self,
        key: &ActorKey<'_>,
        from_sequence: u64,
    ) -> JournalResult<Vec<JournalEntry>> {
        let query = self.sequence_range(
            &self.tables.entries,
            key,
            ENTRY_PREFIX,
            from_sequence,
            u64::MAX,
        );
        collect_pages(query)
            .await?
            .iter()
            .map(|item| {
                let mut entry: JournalEntry = decode_message(item, "entry_data")?;
                entry.sequence = sequence_of(item, ENTRY_PREFIX)?;
                Ok(entry)
            })
            .collect()
    }

    /// Delete entries with sequence <= `sequence`; returns the number deleted.
    pub(super) async fn delete_entries_through(
        &self,
        key: &ActorKey<'_>,
        sequence: u64,
    ) -> JournalResult<u64> {
        let query = self
            .sequence_range(&self.tables.entries, key, ENTRY_PREFIX, 0, sequence)
            .projection_expression("sk");
        self.delete_matching(&self.tables.entries, &key.pk, query)
            .await
    }
}
