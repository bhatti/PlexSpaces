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

//! Durable promises: journaled create/resolve, rebuilt from the journal after the checkpoint.
//!
//! Why separate: promises are an independent feature of the facet (own state, own journal
//! entry types) that shares only the sequence counter and storage with message journaling.
//!
//! ## Recovery and bounds
//! Recovery reads only the journal after the latest checkpoint. Every checkpoint first
//! re-journals the pending promises, so they survive truncation and stay in that delta.
//! Resolved promises are kept for lookup in a bounded map that evicts the oldest resolution,
//! and the number of pending promises is capped, so promise state never grows without bound.

use super::DurabilityFacet;
use crate::{Entry, JournalEntry, JournalError, JournalResult, PromiseCreated, PromiseResolved};
use plexspaces_proto::prost_types;
use std::collections::{HashMap, VecDeque};
use std::time::SystemTime;

/// Most promises that may be pending at once.
const MAX_PENDING_PROMISES: usize = 10_000;

/// Most resolved promises kept for lookup; the oldest resolution is evicted first.
const MAX_RESOLVED_PROMISES: usize = 1_024;

/// Promise result and the time it was resolved.
type Resolution = (Result<Vec<u8>, String>, prost_types::Timestamp);

/// In-memory promise state, rebuilt from the journal on activation.
#[derive(Default)]
pub(super) struct Promises {
    /// Promises created but not yet resolved, with their optional timeout.
    pub(super) pending: HashMap<String, Option<prost_types::Duration>>,
    /// Resolved promises: id -> (result, resolution time).
    pub(super) resolved: HashMap<String, Resolution>,
    /// Resolved ids, oldest first, for eviction.
    resolution_order: VecDeque<String>,
}

impl Promises {
    fn contains(&self, promise_id: &str) -> bool {
        self.pending.contains_key(promise_id) || self.resolved.contains_key(promise_id)
    }

    pub(super) fn resolve(&mut self, promise_id: &str, resolution: Resolution) {
        self.pending.remove(promise_id);
        if self
            .resolved
            .insert(promise_id.to_string(), resolution)
            .is_none()
        {
            self.resolution_order.push_back(promise_id.to_string());
        }
        while self.resolved.len() > MAX_RESOLVED_PROMISES {
            match self.resolution_order.pop_front() {
                Some(oldest) => {
                    self.resolved.remove(&oldest);
                }
                None => break,
            }
        }
    }
}

impl DurabilityFacet {
    /// Create a durable promise
    ///
    /// The existence check, the journal write and the registration happen under one lock, so
    /// concurrent creators of the same id cannot both succeed.
    ///
    /// ## Arguments
    /// * `promise_id` - Unique identifier for the promise
    /// * `timeout` - Optional timeout duration
    ///
    /// ## Errors
    /// - `JournalError::NotAttached` before the facet is attached
    /// - `JournalError::Conflict` if the promise exists or too many promises are pending
    /// - Storage errors while journaling
    pub async fn create_promise(
        &self,
        promise_id: &str,
        timeout: Option<std::time::Duration>,
    ) -> JournalResult<()> {
        self.attached_for_journal()?;
        let timeout = timeout
            .map(prost_types::Duration::try_from)
            .transpose()
            .map_err(|e| JournalError::Conflict(format!("Invalid promise timeout: {e}")))?;
        let mut promises = self.promises.write().await;
        if promises.contains(promise_id) {
            return Err(JournalError::Conflict(format!(
                "Promise {promise_id} already exists"
            )));
        }
        if promises.pending.len() >= MAX_PENDING_PROMISES {
            return Err(JournalError::Conflict(format!(
                "Too many pending promises (limit {MAX_PENDING_PROMISES})"
            )));
        }

        self.context
            .append(Entry::PromiseCreated(PromiseCreated {
                promise_id: promise_id.to_string(),
                timeout: timeout.clone(),
            }))
            .await?;
        promises.pending.insert(promise_id.to_string(), timeout);
        Ok(())
    }

    /// Resolve a promise (fulfilled or rejected)
    ///
    /// The pending check, the journal write and the state change happen under one lock, so a
    /// promise resolves exactly once.
    ///
    /// ## Arguments
    /// * `promise_id` - Promise identifier
    /// * `result` - Result: `Ok(Vec<u8>)` for success, `Err(String)` for error
    ///
    /// ## Errors
    /// - `JournalError::NotAttached` before the facet is attached
    /// - `JournalError::Conflict` if the promise is not pending
    /// - Storage errors while journaling
    pub async fn resolve_promise(
        &self,
        promise_id: &str,
        result: Result<Vec<u8>, String>,
    ) -> JournalResult<()> {
        self.attached_for_journal()?;
        let mut promises = self.promises.write().await;
        if !promises.pending.contains_key(promise_id) {
            return Err(JournalError::Conflict(format!(
                "Promise {promise_id} not found or already resolved"
            )));
        }

        let (result_bytes, error) = match &result {
            Ok(bytes) => (bytes.clone(), String::new()),
            Err(err) => (Vec::new(), err.clone()),
        };
        self.context
            .append(Entry::PromiseResolved(PromiseResolved {
                promise_id: promise_id.to_string(),
                result: result_bytes,
                error,
            }))
            .await?;
        promises.resolve(
            promise_id,
            (result, prost_types::Timestamp::from(SystemTime::now())),
        );
        Ok(())
    }

    /// Get list of pending promises (not yet resolved)
    ///
    /// ## Returns
    /// `JournalResult<Vec<String>>` - List of pending promise IDs
    pub async fn get_pending_promises(&self) -> JournalResult<Vec<String>> {
        Ok(self.promises.read().await.pending.keys().cloned().collect())
    }

    /// Get promise result if resolved
    ///
    /// ## Arguments
    /// * `promise_id` - Promise identifier
    ///
    /// ## Returns
    /// The result and resolution time if the promise is resolved. `None` if it is pending,
    /// unknown, or resolved so long ago that it was evicted (only the most recent
    /// resolutions are kept and recovery only sees those after the latest checkpoint).
    pub async fn get_promise_result(
        &self,
        promise_id: &str,
    ) -> JournalResult<Option<(Result<Vec<u8>, String>, prost_types::Timestamp)>> {
        Ok(self.promises.read().await.resolved.get(promise_id).cloned())
    }

    /// Rebuilds promise state from the journal entries after the latest checkpoint.
    pub(super) async fn load_promises(&self, delta: &[JournalEntry]) {
        let mut loaded = Promises::default();
        for entry in delta {
            match &entry.entry {
                Some(Entry::PromiseCreated(created)) if !loaded.resolved.contains_key(&created.promise_id) => {
                    loaded
                        .pending
                        .insert(created.promise_id.clone(), created.timeout.clone());
                }
                Some(Entry::PromiseResolved(resolved)) => {
                    let result = if resolved.error.is_empty() {
                        Ok(resolved.result.clone())
                    } else {
                        Err(resolved.error.clone())
                    };
                    loaded.resolve(
                        &resolved.promise_id,
                        (result, entry.timestamp.clone().unwrap_or_default()),
                    );
                }
                _ => {}
            }
        }
        *self.promises.write().await = loaded;
    }

    /// Re-journals every pending promise so it follows the checkpoint about to be taken.
    pub(super) async fn carry_forward_pending_promises(&self) -> JournalResult<()> {
        let promises = self.promises.read().await;
        for (promise_id, timeout) in &promises.pending {
            self.context
                .append(Entry::PromiseCreated(PromiseCreated {
                    promise_id: promise_id.clone(),
                    timeout: timeout.clone(),
                }))
                .await?;
        }
        Ok(())
    }
}
