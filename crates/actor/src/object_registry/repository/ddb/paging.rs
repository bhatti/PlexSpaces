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

//! Page-following for DynamoDB scans and queries.
//!
//! DynamoDB applies `Limit` and its 1 MB page cap before the filter expression, so one
//! request can return fewer matches than exist. Callers keep requesting pages until enough
//! matches were collected or the result set is exhausted.

use super::item::Item;
use crate::object_registry::repository::{RepositoryError, RepositoryResult};
use std::future::Future;

/// One fetched page and the key to continue from, `None` on the last page.
pub(super) type Page = (Vec<Item>, Option<Item>);

/// Collects up to `wanted` items by following `fetch` page by page.
///
/// `fetch` receives the exclusive start key of the page to read (`start_key` for the first,
/// `None` there reads from the beginning).
pub(super) async fn collect_pages<F, Fut>(
    wanted: usize,
    mut start_key: Option<Item>,
    mut fetch: F,
) -> RepositoryResult<Vec<Item>>
where
    F: FnMut(Option<Item>) -> Fut,
    Fut: Future<Output = RepositoryResult<Page>>,
{
    let mut items = Vec::new();
    while items.len() < wanted {
        let (page, next) = fetch(start_key).await?;
        items.extend(page);
        match next {
            Some(key) => start_key = Some(key),
            None => break,
        }
    }
    items.truncate(wanted);
    Ok(items)
}

/// Most keys one `BatchGetItem` accepts.
pub(super) const BATCH_GET_LIMIT: usize = 100;

/// Rounds `get_all` makes before giving up on keys DynamoDB keeps leaving unprocessed.
const BATCH_GET_ATTEMPTS: u32 = 6;

/// Wait before the first retry of unprocessed keys; it doubles each round.
const BATCH_GET_BACKOFF: std::time::Duration = std::time::Duration::from_millis(25);

/// Reads the items of `keys` (at most [`BATCH_GET_LIMIT`]) with `fetch`, which returns the items
/// it found and the keys it left unprocessed (throttling). The unprocessed keys are requested
/// again after a growing pause; keys still unprocessed after the last round are an error, never
/// silently missing items.
pub(super) async fn get_all<F, Fut>(keys: Vec<Item>, mut fetch: F) -> RepositoryResult<Vec<Item>>
where
    F: FnMut(Vec<Item>) -> Fut,
    Fut: Future<Output = RepositoryResult<(Vec<Item>, Vec<Item>)>>,
{
    let mut found = Vec::with_capacity(keys.len());
    let mut pending = keys;
    for attempt in 0..BATCH_GET_ATTEMPTS {
        if pending.is_empty() {
            return Ok(found);
        }
        if attempt > 0 {
            tokio::time::sleep(BATCH_GET_BACKOFF * 2u32.pow(attempt - 1)).await;
        }
        let (items, unprocessed) = fetch(pending).await?;
        found.extend(items);
        pending = unprocessed;
    }
    if pending.is_empty() {
        Ok(found)
    } else {
        Err(RepositoryError::Storage(format!(
            "BatchGetItem left {} keys unprocessed after {BATCH_GET_ATTEMPTS} attempts",
            pending.len()
        )))
    }
}

/// Sums the counts of the pages produced by `fetch`, following continuation keys to the end.
///
/// For `Select::Count` requests: the matches are counted by DynamoDB, so a registry larger than
/// any in-memory limit is still counted exactly.
pub(super) async fn count_pages<F, Fut>(mut fetch: F) -> RepositoryResult<usize>
where
    F: FnMut(Option<Item>) -> Fut,
    Fut: Future<Output = RepositoryResult<(usize, Option<Item>)>>,
{
    let mut total = 0;
    let mut start_key = None;
    loop {
        let (count, next) = fetch(start_key).await?;
        total += count;
        match next {
            Some(key) => start_key = Some(key),
            None => return Ok(total),
        }
    }
}
