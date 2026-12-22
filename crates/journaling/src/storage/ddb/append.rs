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

//! Append-only writes with storage-assigned sequences.
//!
//! ## Why
//! DynamoDB has no `MAX(sequence) + 1`. A sequence of 0 is assigned from the actor's last
//! stored sort key (read strongly consistent), and every row is written with
//! `attribute_not_exists(pk)`, so two writers that pick the same sequence cannot both
//! succeed: the loser re-reads the last key and retries with a jittered backoff. An
//! explicit sequence that already exists is an error, never an overwrite. Reading only the
//! last key keeps assignment at one small query regardless of journal length.
//!
//! A batch is one `TransactWriteItems` call (all or none), so it is limited to 100 rows.

use super::items::{condition_failed, ensure_fits, jitter, sdk_err, sequence_of, ActorKey, Item};
use super::DynamoDBJournalStorage;
use crate::storage::support::Scope;
use aws_sdk_dynamodb::operation::transact_write_items::TransactWriteItemsError;
use aws_sdk_dynamodb::types::{Put, TransactWriteItem};
use plexspaces_service_traits::{JournalError, JournalResult};
use std::collections::{HashMap, HashSet};
use std::time::Duration;

/// DynamoDB's limit on the number of operations in one transaction.
const TRANSACTION_LIMIT: usize = 100;

/// Attempts at an append whose assigned sequences lost a race.
const APPEND_ATTEMPTS: u32 = 8;
const APPEND_BACKOFF: Duration = Duration::from_millis(20);

/// A journal row (entry or event) that can be appended.
pub(super) trait AppendRow {
    /// Sort-key prefix of this kind of row.
    const PREFIX: &'static str;

    /// Actor the row belongs to.
    fn actor_id(&self) -> &str;

    /// Sequence supplied by the caller; 0 asks the storage to assign one.
    fn sequence(&self) -> u64;

    /// The item to store under `scope` once `sequence` is final.
    fn item(&self, scope: Scope<'_>, sequence: u64) -> JournalResult<Item>;
}

/// How a conditional write ended.
enum Written {
    Done,
    /// A row with the same key exists.
    Conflict,
    /// The service cancelled the write for a transient reason (for example a competing transaction).
    Contended,
}

impl DynamoDBJournalStorage {
    /// Append `rows` atomically and return the sequence each was stored under.
    pub(super) async fn append_rows<R: AppendRow>(
        &self,
        table: &str,
        scope: Scope<'_>,
        rows: &[R],
    ) -> JournalResult<Vec<u64>> {
        if rows.len() > TRANSACTION_LIMIT {
            return Err(JournalError::Unsupported(format!(
                "DynamoDB appends are transactional and limited to {TRANSACTION_LIMIT} rows, got {}",
                rows.len()
            )));
        }
        let mut explicit = HashSet::new();
        for row in rows.iter().filter(|r| r.sequence() != 0) {
            if !explicit.insert((row.actor_id(), row.sequence())) {
                return Err(JournalError::SequenceConflict {
                    actor_id: row.actor_id().to_string(),
                    sequence: row.sequence(),
                });
            }
        }

        for attempt in 0..APPEND_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(jitter(APPEND_BACKOFF * 2u32.pow(attempt - 1))).await;
            }
            let sequences = self.assign_sequences(table, scope, rows).await?;
            let items = rows
                .iter()
                .zip(&sequences)
                .map(|(row, sequence)| row.item(scope, *sequence))
                .collect::<JournalResult<Vec<_>>>()?;
            match self.write_new(table, items).await? {
                Written::Done => return Ok(sequences),
                // Only an assigned sequence can be re-assigned; an explicit duplicate stays one.
                Written::Conflict if rows.iter().all(|r| r.sequence() != 0) => {
                    let row = &rows[0];
                    return Err(JournalError::SequenceConflict {
                        actor_id: row.actor_id().to_string(),
                        sequence: row.sequence(),
                    });
                }
                Written::Conflict | Written::Contended => {}
            }
        }
        Err(JournalError::SequenceConflict {
            actor_id: rows
                .first()
                .map(|r| r.actor_id().to_string())
                .unwrap_or_default(),
            sequence: 0,
        })
    }

    /// Final sequence of every row: explicit ones as given, zeros numbered after the actor's
    /// last stored sequence (and after any explicit one earlier in the batch).
    async fn assign_sequences<R: AppendRow>(
        &self,
        table: &str,
        scope: Scope<'_>,
        rows: &[R],
    ) -> JournalResult<Vec<u64>> {
        let mut last: HashMap<&str, u64> = HashMap::new();
        for row in rows.iter().filter(|r| r.sequence() == 0) {
            if !last.contains_key(row.actor_id()) {
                last.insert(
                    row.actor_id(),
                    self.last_sequence::<R>(table, &ActorKey::new(scope, row.actor_id()))
                        .await?,
                );
            }
        }
        Ok(rows
            .iter()
            .map(|row| match (row.sequence(), last.get_mut(row.actor_id())) {
                (0, Some(last)) => {
                    *last += 1;
                    *last
                }
                (explicit, Some(last)) => {
                    *last = (*last).max(explicit);
                    explicit
                }
                (explicit, None) => explicit,
            })
            .collect())
    }

    /// Highest stored sequence of the actor for this kind of row, 0 when there is none.
    pub(super) async fn last_sequence<R: AppendRow>(
        &self,
        table: &str,
        key: &ActorKey<'_>,
    ) -> JournalResult<u64> {
        let page = self
            .sequence_range(table, key, R::PREFIX, 0, u64::MAX)
            .scan_index_forward(false)
            .limit(1)
            .projection_expression("sk")
            .send()
            .await
            .map_err(sdk_err("query"))?;
        page.items()
            .first()
            .map_or(Ok(0), |item| sequence_of(item, R::PREFIX))
    }

    /// Store `items` only if none of their keys exist; several items are one transaction.
    async fn write_new(&self, table: &str, mut items: Vec<Item>) -> JournalResult<Written> {
        for item in &items {
            ensure_fits(item, "journal record")?;
        }
        if items.len() == 1 {
            let result = self
                .client
                .put_item()
                .table_name(table)
                .set_item(items.pop())
                .condition_expression("attribute_not_exists(pk)")
                .send()
                .await;
            return match result {
                Ok(_) => Ok(Written::Done),
                Err(e) if condition_failed(&e) => Ok(Written::Conflict),
                Err(e) => Err(sdk_err("put_item")(e)),
            };
        }

        let writes = items
            .into_iter()
            .map(|item| {
                Put::builder()
                    .table_name(table)
                    .set_item(Some(item))
                    .condition_expression("attribute_not_exists(pk)")
                    .build()
                    .map(|put| TransactWriteItem::builder().put(put).build())
                    .map_err(|e| {
                        JournalError::Storage(format!("Failed to build transaction item: {e}"))
                    })
            })
            .collect::<JournalResult<Vec<_>>>()?;
        match self
            .client
            .transact_write_items()
            .set_transact_items(Some(writes))
            .send()
            .await
        {
            Ok(_) => Ok(Written::Done),
            Err(e) => match e.as_service_error() {
                Some(TransactWriteItemsError::TransactionCanceledException(cancelled)) => {
                    let conflict = cancelled
                        .cancellation_reasons()
                        .iter()
                        .any(|r| r.code() == Some("ConditionalCheckFailed"));
                    Ok(if conflict {
                        Written::Conflict
                    } else {
                        Written::Contended
                    })
                }
                _ => Err(sdk_err("transact_write_items")(e)),
            },
        }
    }
}
