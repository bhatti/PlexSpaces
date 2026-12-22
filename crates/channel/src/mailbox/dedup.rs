// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Idempotent admission through the node-wide [`IdempotencyStore`].
//!
//! # Lifecycle of a keyed message
//! 1. **Enqueue**: [`Deduplicator::claim`] atomically records the key as in flight and tells the
//!    mailbox whether it is the first sender. Only the first sender queues the message; retries
//!    and concurrent duplicates are skipped.
//! 2. **Rejected enqueue**: when the queue then refuses or discards the message,
//!    [`Deduplicator::abort`] releases the key so the client's retry is accepted as new.
//! 3. **Processing finished**: [`Deduplicator::complete`] marks the key completed (done off the
//!    enqueue path, from `ack_message`). Later duplicates are recognised at enqueue, and a
//!    redelivery of the same message after a crash is recognised by [`Deduplicator::is_completed`]
//!    (a read-only lookup) and skipped.
//! 4. **Failed, never retried**: an in-memory mailbox has no redelivery, so a failed message
//!    releases its key with [`Deduplicator::abort`].
//!
//! # Scope of a key
//! The store is node-wide and scoped by (tenant, namespace), but a client's idempotency key only
//! means "deliver this message to *this* actor once". The mailbox id is therefore part of the key
//! handed to the store ([`idempotency_store_key`]): the same key sent to actor A and then to
//! actor B is two independent entries, instead of B's message being swallowed as a duplicate of
//! A's.
//!
//! Store failures never block delivery: an unavailable store degrades to at-least-once (the
//! message is delivered, untracked) rather than dropping traffic.

use plexspaces_service_traits::{IdempotencyClaim, IdempotencyStatus, IdempotencyStore};
use std::sync::Arc;

/// Result of trying to claim an idempotency key at enqueue.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Admission {
    /// This sender owns the key: queue the message, then complete or abort the key.
    Claimed,
    /// The key was already seen or is being processed: skip the message.
    Duplicate,
    /// The store is unavailable: queue the message without tracking it.
    Untracked,
}

/// The key a mailbox stores for the client key `key`: `<len>:<mailbox_id>:<key>`.
///
/// The length prefix makes the pair unambiguous whatever characters the id contains, so two
/// different (mailbox, key) pairs can never produce the same store key. Needed by anything that
/// inspects the shared store directly (tests, operators); mailboxes apply it themselves.
pub fn idempotency_store_key(mailbox_id: &str, key: &str) -> String {
    format!("{}:{mailbox_id}:{key}", mailbox_id.len())
}

/// Binds an [`IdempotencyStore`] to one mailbox: its tenant, namespace, and id.
pub(crate) struct Deduplicator {
    store: Arc<dyn IdempotencyStore>,
    tenant_id: String,
    namespace: String,
    mailbox_id: String,
}

impl Deduplicator {
    pub(crate) fn new(
        store: Arc<dyn IdempotencyStore>,
        tenant_id: String,
        namespace: String,
        mailbox_id: String,
    ) -> Self {
        Self {
            store,
            tenant_id,
            namespace,
            mailbox_id,
        }
    }

    fn store_key(&self, key: &str) -> String {
        idempotency_store_key(&self.mailbox_id, key)
    }

    /// Atomically claim `key` for an incoming message.
    pub(crate) async fn claim(&self, key: &str) -> Admission {
        match self
            .store
            .claim(&self.tenant_id, &self.namespace, &self.store_key(key))
            .await
        {
            Ok(IdempotencyClaim::NewClaim) => Admission::Claimed,
            Ok(IdempotencyClaim::InFlight | IdempotencyClaim::Completed(_)) => Admission::Duplicate,
            Err(e) => {
                tracing::warn!(error = %e, "idempotency store unavailable; delivering untracked");
                Admission::Untracked
            }
        }
    }

    /// True when `key` finished processing before, so a redelivered copy must be skipped.
    ///
    /// A key that is in flight, expired, or unknown (or a store failure) is not completed: the
    /// message is delivered, because processing it twice is safe and losing it is not. This is a
    /// read-only lookup: it never records the key, so a message that was not skipped leaves no
    /// trace that a later retry could mistake for a duplicate.
    pub(crate) async fn is_completed(&self, key: &str) -> bool {
        match self
            .store
            .peek(&self.tenant_id, &self.namespace, &self.store_key(key))
            .await
        {
            Ok(Some(IdempotencyStatus::Completed(_))) => true,
            Ok(_) => false,
            Err(e) => {
                tracing::warn!(error = %e, "idempotency store unavailable; redelivering without a check");
                false
            }
        }
    }

    /// Mark `key` as handled.
    pub(crate) async fn complete(&self, key: &str) {
        if let Err(e) = self
            .store
            .complete_record(&self.tenant_id, &self.namespace, &self.store_key(key), None)
            .await
        {
            tracing::warn!(error = %e, "idempotency store could not complete record");
        }
    }

    /// Release `key` because its message will not be processed.
    pub(crate) async fn abort(&self, key: &str) {
        if let Err(e) = self
            .store
            .abort_record(&self.tenant_id, &self.namespace, &self.store_key(key))
            .await
        {
            tracing::warn!(error = %e, "idempotency store could not release record");
        }
    }
}

#[cfg(test)]
mod tests;
