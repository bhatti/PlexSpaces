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

//! A single-use "wait for one reply" primitive (`Mutex` + `Notify`) and a registry of them
//! keyed by correlation id.
//!
//! `ActorRef::ask` does NOT use this: it waits on a one-shot channel in `pending_asks`. This
//! module only waits; it never routes a reply. The registry implements [`Service`] so a node can
//! register it (`ServiceName::ServiceNameReplyWaiterRegistry`).

use crate::Service;
use plexspaces_common::ServiceNameExt;
use plexspaces_proto::common::v1::Message;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::sync::{Mutex, Notify, RwLock};

/// Waits asynchronously for exactly one reply message, with a timeout.
///
/// Clones share the same slot, so one clone can `notify` while another `wait`s.
#[derive(Clone)]
pub struct ReplyWaiter {
    reply: Arc<Mutex<Option<Message>>>,
    notify: Arc<Notify>,
}

impl ReplyWaiter {
    /// Creates an empty waiter.
    pub fn new() -> Self {
        Self {
            reply: Arc::new(Mutex::new(None)),
            notify: Arc::new(Notify::new()),
        }
    }

    /// Waits up to `timeout` for the reply; `Err(Timeout)` if none arrives.
    pub async fn wait(&self, timeout: Duration) -> Result<Message, ReplyWaiterError> {
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!("[REPLY_WAITER] WAIT START: timeout={:?}", timeout);
        }

        let timeout_future = tokio::time::sleep(timeout);
        let wait_future = async {
            loop {
                let mut reply = self.reply.lock().await;
                if let Some(msg) = reply.take() {
                    if tracing::enabled!(tracing::Level::TRACE) {
                        tracing::trace!(
                            "[REPLY_WAITER] WAIT SUCCESS: Received reply, sender={}, receiver={}, correlation_id={}",
                            msg.sender_id, msg.receiver_id, msg.correlation_id
                        );
                    }
                    return Ok(msg);
                }
                drop(reply);

                if tracing::enabled!(tracing::Level::TRACE) {
                    tracing::trace!("[REPLY_WAITER] WAITING: Waiting for notification...");
                }
                self.notify.notified().await;
                if tracing::enabled!(tracing::Level::TRACE) {
                    tracing::trace!("[REPLY_WAITER] NOTIFIED: Woken up, checking for reply...");
                }
            }
        };

        tokio::select! {
            result = wait_future => {
                if tracing::enabled!(tracing::Level::TRACE) {
                    match &result {
                        Ok(msg) => {
                            tracing::trace!(
                                "[REPLY_WAITER] WAIT COMPLETED: Reply received, sender={}, receiver={}, correlation_id={}",
                                msg.sender_id, msg.receiver_id, msg.correlation_id
                            );
                        }
                        Err(e) => {
                            tracing::trace!(
                                "[REPLY_WAITER] WAIT ERROR: error={:?}",
                                e
                            );
                        }
                    }
                }
                result
            },
            _ = timeout_future => {
                if tracing::enabled!(tracing::Level::TRACE) {
                    tracing::trace!("[REPLY_WAITER] WAIT TIMEOUT: timeout={:?}", timeout);
                }
                Err(ReplyWaiterError::Timeout)
            },
        }
    }

    /// Stores `reply` and wakes the waiter; `Err(AlreadySet)` if a reply was already stored.
    pub async fn notify(&self, reply: Message) -> Result<(), ReplyWaiterError> {
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(
                "[REPLY_WAITER] NOTIFY START: reply_sender={}, reply_receiver={}, correlation_id={}",
                reply.sender_id, reply.receiver_id, reply.correlation_id
            );
        }

        let mut stored_reply = self.reply.lock().await;

        if stored_reply.is_some() {
            return Err(ReplyWaiterError::AlreadySet);
        }

        *stored_reply = Some(reply.clone());
        drop(stored_reply);

        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(
                "[REPLY_WAITER] NOTIFYING: correlation_id={}, reply_sender={}, reply_receiver={}",
                reply.correlation_id,
                reply.sender_id,
                reply.receiver_id
            );
        }
        self.notify.notify_one();

        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(
                "[REPLY_WAITER] NOTIFY SUCCESS: correlation_id={:?}",
                reply.correlation_id
            );
        }
        Ok(())
    }
}

impl Default for ReplyWaiter {
    fn default() -> Self {
        Self::new()
    }
}

/// Table of [`ReplyWaiter`]s keyed by correlation id. A waiter is removed when notified.
#[derive(Clone)]
pub struct ReplyWaiterRegistry {
    waiters: Arc<RwLock<HashMap<String, ReplyWaiter>>>,
}

impl ReplyWaiterRegistry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self {
            waiters: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Registers `waiter` under `correlation_id`, replacing any previous one.
    pub async fn register(&self, correlation_id: String, waiter: ReplyWaiter) {
        let mut waiters = self.waiters.write().await;
        waiters.insert(correlation_id.clone(), waiter);
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(
                "[REPLY_WAITER_REGISTRY] Registered waiter: correlation_id={}, total_waiters={}",
                correlation_id,
                waiters.len()
            );
        }
    }

    /// Delivers `reply` to the waiter for `correlation_id` and removes it; false if none is registered.
    pub async fn notify(&self, correlation_id: &str, reply: Message) -> bool {
        let mut waiters = self.waiters.write().await;
        let waiters_count = waiters.len();
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(
                "[REPLY_WAITER_REGISTRY] notify called: correlation_id={}, waiters_count={}",
                correlation_id,
                waiters_count
            );
        }
        if let Some(waiter) = waiters.remove(correlation_id) {
            drop(waiters);
            if tracing::enabled!(tracing::Level::TRACE) {
                tracing::trace!(
                    "[REPLY_WAITER_REGISTRY] Found waiter for correlation_id={}, notifying...",
                    correlation_id
                );
            }
            match waiter.notify(reply).await {
                Ok(()) => {
                    if tracing::enabled!(tracing::Level::TRACE) {
                        tracing::trace!("[REPLY_WAITER_REGISTRY] Waiter notified successfully: correlation_id={}", correlation_id);
                    }
                    return true;
                }
                Err(e) => {
                    tracing::warn!(
                        "[REPLY_WAITER_REGISTRY] Failed to notify waiter: correlation_id={}, reason={}",
                        correlation_id, e
                    );
                }
            }
        } else if tracing::enabled!(tracing::Level::TRACE) {
            let available_ids: Vec<String> = waiters.keys().cloned().collect();
            tracing::trace!(
                "[REPLY_WAITER_REGISTRY] No waiter found for correlation_id={}, available_ids={:?}",
                correlation_id,
                available_ids
            );
        }
        false
    }

    /// Removes the waiter for `correlation_id` (cleanup after a timeout or error).
    pub async fn remove(&self, correlation_id: &str) {
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(
                "ReplyWaiterRegistry::remove: correlation_id={}",
                correlation_id
            );
        }
        let mut waiters = self.waiters.write().await;
        waiters.remove(correlation_id);
    }
}

impl Default for ReplyWaiterRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl Service for ReplyWaiterRegistry {
    fn service_name(&self) -> String {
        crate::ServiceName::ServiceNameReplyWaiterRegistry
            .as_str()
            .to_string()
    }
}

/// Errors that can occur when waiting for a reply
#[derive(Debug, Error)]
pub enum ReplyWaiterError {
    /// Timed out waiting for a reply
    #[error("Timeout waiting for reply")]
    Timeout,
    /// No reply was received (sender dropped)
    #[error("No reply received")]
    NoReply,
    /// Reply was already set (duplicate reply)
    #[error("Reply already set")]
    AlreadySet,
}
