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

//! K-way merge of ordered streams that may each be cut short.
//!
//! DynamoDB can only order the items of ONE query, so a list that spans several queries (one
//! per status, or one per recovery shard) is read as several ordered streams and merged here
//! into one page in one order. This is the same merge the SQL backend gets from `ORDER BY`.
//!
//! Pure and synchronous: the DynamoDB storage reads each stream (a bounded number of items
//! after a cursor), calls [`merge`], and derives the next token from the [`Merged`] result. It
//! has no DynamoDB types, so the rules below are unit tested without DynamoDB.
//!
//! ## Design decisions
//! - **A stream is complete up to its horizon.** A stream that was cut short (it reached its
//!   item count, or the read hit the per-call cap) says "there may be more" with a horizon: the
//!   key of the last item the read EVALUATED, which can lie beyond its last returned item when a
//!   filter removed items. Nothing of that stream before the horizon is missing, nothing after
//!   it is known. An item may be emitted only if its key is not after the horizon of any cut
//!   stream; otherwise an unseen item of that stream could belong before it. Rejected: emitting
//!   the smallest head regardless, which skips rows when a filtered read is capped.
//! - **Progress.** When nothing can be emitted because every head lies beyond a horizon (or
//!   there is no head), the page is short and its position is the smallest horizon: everything
//!   up to it is known to hold no item, so the next call starts there.
//! - **Duplicates.** The same key read from two streams (an eventually consistent index showing
//!   one item in two partitions during a status change) is emitted once.

use std::collections::VecDeque;

/// One ordered stream: the items of one query after its cursor.
pub(crate) struct Stream<K, T> {
    /// The items read, in the stream's order, each with its key.
    pub items: Vec<(K, T)>,
    /// `None` if the stream ended (no item after the last one). `Some(key)` if more may exist:
    /// the key of the last item the read evaluated; the stream is complete up to it.
    pub horizon: Option<K>,
}

/// What happened to one stream in a merge, to derive its next cursor from.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct StreamOutcome<K> {
    /// The key of the last item of this stream that was emitted.
    pub last_emitted: Option<K>,
    /// Items read from this stream and not emitted.
    pub left: usize,
    /// The horizon the stream came with (see [`Stream::horizon`]).
    pub horizon: Option<K>,
}

/// The result of [`merge`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Merged<K, T> {
    /// The emitted items, in key order, with their key.
    pub emitted: Vec<(K, T)>,
    /// One entry per input stream, in the order given.
    pub streams: Vec<StreamOutcome<K>>,
    /// Whether anything may follow: an unemitted item, or a stream that was cut short.
    pub more: bool,
    /// The position to continue after when [`Self::more`]: the key of the last emitted item,
    /// or, if nothing was emitted, the smallest horizon (see the module documentation).
    pub position: Option<K>,
}

/// Merges `streams` into at most `limit` items in key order (see the module documentation).
/// Each stream must be sorted by key. `limit` must be at least 1.
pub(crate) fn merge<K: Ord + Clone, T>(streams: Vec<Stream<K, T>>, limit: usize) -> Merged<K, T> {
    let horizons: Vec<Option<K>> = streams
        .iter()
        .map(|stream| stream.horizon.clone())
        .collect();
    let smallest_horizon = horizons.iter().flatten().min().cloned();
    let mut buffers: Vec<VecDeque<(K, T)>> = streams
        .into_iter()
        .map(|stream| stream.items.into())
        .collect();
    let mut last_emitted: Vec<Option<K>> = vec![None; buffers.len()];
    let mut emitted: Vec<(K, T)> = Vec::new();
    while emitted.len() < limit {
        let Some(from) = buffers
            .iter()
            .enumerate()
            .filter_map(|(index, buffer)| buffer.front().map(|(key, _)| (key, index)))
            .min()
            .map(|(_, index)| index)
        else {
            break;
        };
        let Some((key, item)) = buffers[from].pop_front() else {
            break;
        };
        if smallest_horizon
            .as_ref()
            .is_some_and(|horizon| key > *horizon)
        {
            buffers[from].push_front((key, item));
            break;
        }
        last_emitted[from] = Some(key.clone());
        if emitted.last().is_some_and(|(previous, _)| *previous == key) {
            continue;
        }
        emitted.push((key, item));
    }
    let streams: Vec<StreamOutcome<K>> = buffers
        .iter()
        .zip(last_emitted)
        .zip(horizons)
        .map(|((buffer, last_emitted), horizon)| StreamOutcome {
            last_emitted,
            left: buffer.len(),
            horizon,
        })
        .collect();
    let more = streams
        .iter()
        .any(|stream| stream.left > 0 || stream.horizon.is_some());
    let position = if more {
        emitted
            .last()
            .map(|(key, _)| key.clone())
            .or(smallest_horizon)
    } else {
        None
    };
    Merged {
        emitted,
        streams,
        more,
        position,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(items: &[u32], horizon: Option<u32>) -> Stream<u32, u32> {
        Stream {
            items: items.iter().map(|&key| (key, key * 10)).collect(),
            horizon,
        }
    }

    fn keys(merged: &Merged<u32, u32>) -> Vec<u32> {
        merged.emitted.iter().map(|(key, _)| *key).collect()
    }

    #[test]
    fn streams_are_merged_into_one_order_and_cut_at_the_limit() {
        let merged = merge(
            vec![stream(&[1, 4, 7], Some(7)), stream(&[2, 3, 9], Some(9))],
            4,
        );
        assert_eq!(keys(&merged), [1, 2, 3, 4]);
        assert!(merged.more);
        assert_eq!(merged.position, Some(4));
        assert_eq!(merged.streams[0].last_emitted, Some(4));
        assert_eq!(merged.streams[0].left, 1);
        assert_eq!(merged.streams[1].left, 1);
    }

    #[test]
    fn exhausted_streams_end_the_list() {
        let merged = merge(vec![stream(&[1, 3], None), stream(&[2], None)], 5);
        assert_eq!(keys(&merged), [1, 2, 3]);
        assert!(!merged.more);
        assert_eq!(merged.position, None);
        assert_eq!(merge::<u32, u32>(vec![], 3).emitted, vec![]);
        assert!(!merge(vec![stream(&[], None)], 3).more);
    }

    #[test]
    fn an_item_beyond_the_horizon_of_a_cut_stream_is_held_back() {
        // Stream 0 was cut at 5 (its filter ate 3..=5): an unseen 4 could exist, so 6 and 8 of
        // stream 1 must wait; 2 is before the horizon and goes out
        let merged = merge(vec![stream(&[1], Some(5)), stream(&[2, 6, 8], None)], 10);
        assert_eq!(keys(&merged), [1, 2]);
        assert!(merged.more);
        assert_eq!(merged.position, Some(2));
        assert_eq!(merged.streams[1].left, 2);
    }

    #[test]
    fn nothing_emitted_continues_at_the_smallest_horizon() {
        let merged = merge(vec![stream(&[], Some(7)), stream(&[9], Some(12))], 10);
        assert!(merged.emitted.is_empty());
        assert!(merged.more);
        assert_eq!(merged.position, Some(7));
    }

    #[test]
    fn the_same_key_in_two_streams_is_emitted_once() {
        let merged = merge(vec![stream(&[1, 2], None), stream(&[2, 3], None)], 10);
        assert_eq!(keys(&merged), [1, 2, 3]);
    }

    #[test]
    fn an_item_at_the_horizon_is_emitted() {
        let merged = merge(vec![stream(&[4], Some(4)), stream(&[3], None)], 10);
        assert_eq!(keys(&merged), [3, 4]);
        assert!(merged.more, "stream 0 may have more behind its horizon");
        assert_eq!(merged.position, Some(4));
    }
}
