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

//! Table of in-flight `ask` calls: one-shot channels keyed by correlation id.
//!
//! `ActorRegistry::ask` registers an entry and awaits the receiver; when the reply reaches
//! `dispatch_local_message`, the registry calls [`PendingAsks::resolve`] and the waiting `ask`
//! wakes. No actor or mailbox exists per ask. A background task sweeps entries whose timeout
//! passed (see [`PendingAsks::start_gc`]).
//!
//! ## Tenant isolation
//!
//! Correlation IDs are ULIDs, unique per ask, but a reply is accepted from anyone who can
//! name the id, so each entry also records the tenant of the asker and `resolve()` only
//! delivers a reply sent in that tenant. A reply that carries a correlation id of another
//! tenant's ask is dropped and the entry stays pending. Only the tenant is compared, not the
//! namespace: an actor shared across namespaces replies from its own namespace.

use std::collections::HashMap;
use std::env;
use std::sync::Arc;
use std::time::Duration;

use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use plexspaces_proto::common::v1::Message;
// Tokio's instant follows paused test time, which std's does not.
use tokio::sync::oneshot;
use tokio::time::Instant;

/// Default ask timeout when none is specified (30 seconds).
const DEFAULT_ASK_TIMEOUT_SECS: u64 = 30;

/// Environment variable that overrides the default ask timeout in milliseconds.
pub const ASK_TIMEOUT_ENV: &str = "PLEXSPACES_ASK_TIMEOUT_MS";

/// GC sweep interval.
const GC_INTERVAL: Duration = Duration::from_secs(5);

/// Most asks one tenant may have in flight at once; further asks are refused until replies
/// arrive or entries expire, so one tenant cannot grow the table without bound.
pub const MAX_PENDING_ASKS_PER_TENANT: usize = 10_000;

/// Why [`PendingAsks::register`] refused an ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RegisterError {
    /// The tenant already has [`MAX_PENDING_ASKS_PER_TENANT`] asks in flight.
    #[error("at most {MAX_PENDING_ASKS_PER_TENANT} asks may be in flight per tenant")]
    TooManyPending,
    /// An ask with this id is in flight. Refused, not replaced: the replaced waiter would be
    /// told the actor stopped. Surfaces as `InvalidOperation` (INVALID_ARGUMENT).
    #[error("the correlation id is already in flight")]
    DuplicateCorrelationId,
}

/// The default ask timeout from the raw value of [`ASK_TIMEOUT_ENV`]: milliseconds, or 30
/// seconds when the value is absent or not a number. Kept free of the process environment so
/// it can be tested without mutating it.
fn parse_default_timeout(raw: Option<&str>) -> Duration {
    raw.and_then(|v| v.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(Duration::from_secs(DEFAULT_ASK_TIMEOUT_SECS))
}

struct PendingAskEntry {
    /// Tenant of the asker; only a reply sent in this tenant resolves the entry. Shared with the
    /// tenant's counter key, so an ask does not copy it.
    tenant_id: Arc<str>,
    tx: oneshot::Sender<Message>,
    expires_at: Instant,
}

/// The in-flight ask table (sharded `DashMap`, so no global lock). Each entry holds the
/// sender half of a one-shot channel, the asker's tenant and a deadline.
pub struct PendingAsks {
    entries: DashMap<String, PendingAskEntry>,
    /// In-flight asks per tenant, to enforce [`MAX_PENDING_ASKS_PER_TENANT`]. A tenant's counter
    /// stays at zero until the sweep drops it, so the steady state of a tenant that asks one
    /// request at a time finds its counter instead of creating it (and its key) per ask.
    per_tenant: DashMap<Arc<str>, usize>,
    default_timeout: Duration,
}

impl PendingAsks {
    /// Creates a new `PendingAsks` with an explicit default timeout.
    pub fn new(default_timeout: Duration) -> Self {
        PendingAsks {
            entries: DashMap::with_shard_amount(16),
            per_tenant: DashMap::new(),
            default_timeout,
        }
    }

    /// Creates `PendingAsks` reading `PLEXSPACES_ASK_TIMEOUT_MS` from the environment.
    /// Falls back to 30 seconds if the variable is absent or invalid.
    pub fn from_env() -> Self {
        Self::new(parse_default_timeout(
            env::var(ASK_TIMEOUT_ENV).ok().as_deref(),
        ))
    }

    /// Returns the configured default timeout.
    pub fn default_timeout(&self) -> Duration {
        self.default_timeout
    }

    /// Registers an in-flight ask and returns the receiver the asker awaits.
    ///
    /// `correlation_id` must be a ULID generated by the caller; `tenant_id` is the asker's
    /// tenant, the only one whose reply resolves the ask.
    ///
    /// # Errors
    /// [`RegisterError::TooManyPending`] when the tenant already has
    /// [`MAX_PENDING_ASKS_PER_TENANT`] asks in flight; [`RegisterError::DuplicateCorrelationId`]
    /// when the id is in flight.
    pub fn register(
        &self,
        correlation_id: String,
        tenant_id: &str,
        timeout: Duration,
    ) -> Result<oneshot::Receiver<Message>, RegisterError> {
        // The tenant slot is taken first and the entry inserted second, so a concurrent sweep
        // that finds the entry always finds its slot counted (the reverse order let a zero
        // timeout be swept before its count existed and left the counter one too high). The two
        // maps are never locked together.
        let Some(tenant) = self.take_slot(tenant_id) else {
            return Err(RegisterError::TooManyPending);
        };
        let (tx, rx) = oneshot::channel();
        match self.entries.entry(correlation_id) {
            Entry::Occupied(_) => {
                self.release(tenant_id, 1);
                return Err(RegisterError::DuplicateCorrelationId);
            }
            Entry::Vacant(slot) => {
                slot.insert(PendingAskEntry {
                    tenant_id: tenant,
                    tx,
                    expires_at: Instant::now() + timeout,
                });
            }
        }
        Ok(rx)
    }

    /// Counts one more in-flight ask for `tenant_id` and returns the tenant's shared key, or
    /// `None` at the cap.
    fn take_slot(&self, tenant_id: &str) -> Option<Arc<str>> {
        if let Some(mut in_flight) = self.per_tenant.get_mut(tenant_id) {
            if *in_flight >= MAX_PENDING_ASKS_PER_TENANT {
                return None;
            }
            *in_flight += 1;
            return Some(Arc::clone(in_flight.key()));
        }
        let mut in_flight = self.per_tenant.entry(Arc::from(tenant_id)).or_insert(0);
        if *in_flight >= MAX_PENDING_ASKS_PER_TENANT {
            return None;
        }
        *in_flight += 1;
        Some(Arc::clone(in_flight.key()))
    }

    /// Takes `count` asks of `tenant_id` out of the in-flight count. The counter is dropped by
    /// the next sweep once it is zero (see [`Self::sweep_expired`]).
    fn release(&self, tenant_id: &str, count: usize) {
        if let Some(mut in_flight) = self.per_tenant.get_mut(tenant_id) {
            *in_flight = in_flight.saturating_sub(count);
        }
    }

    /// Delivers a reply, sent in tenant `tenant_id`, to the waiting ask.
    ///
    /// Returns `true` if the entry was found, belongs to that tenant, and the message was
    /// delivered. Returns `false` if the entry is absent (already resolved, expired, or
    /// cancelled) or belongs to another tenant, in which case it stays pending.
    pub fn resolve(&self, correlation_id: &str, tenant_id: &str, reply: Message) -> bool {
        let Some((_, entry)) = self
            .entries
            .remove_if(correlation_id, |_, entry| &*entry.tenant_id == tenant_id)
        else {
            return false;
        };
        self.release(&entry.tenant_id, 1);
        // send() fails only if the asker already gave up (timeout or cancel); that is expected.
        entry.tx.send(reply).is_ok()
    }

    /// Cancels an in-flight ask, e.g. when the request could not be dispatched.
    pub fn cancel(&self, correlation_id: &str) {
        if let Some((_, entry)) = self.entries.remove(correlation_id) {
            self.release(&entry.tenant_id, 1);
        }
    }

    /// Fail an in-flight ask whose request the tenant `tenant_id` is handling: like
    /// [`resolve`](Self::resolve) it only touches an ask of that tenant, so a message that names
    /// another tenant's correlation id cannot cancel that ask. Returns whether it was failed.
    pub fn cancel_for_tenant(&self, correlation_id: &str, tenant_id: &str) -> bool {
        let Some((_, entry)) = self
            .entries
            .remove_if(correlation_id, |_, entry| &*entry.tenant_id == tenant_id)
        else {
            return false;
        };
        self.release(&entry.tenant_id, 1);
        true
    }

    /// Removes entries whose deadline has passed and returns how many, and drops the counters
    /// of tenants with nothing in flight; run by the GC task.
    pub fn sweep_expired(&self) -> usize {
        let now = Instant::now();
        let mut expired: HashMap<Arc<str>, usize> = HashMap::new();
        self.entries.retain(|_, entry| {
            if entry.expires_at <= now {
                *expired.entry(Arc::clone(&entry.tenant_id)).or_default() += 1;
                false
            } else {
                true
            }
        });
        let count = expired.values().sum();
        for (tenant_id, expired) in expired {
            self.release(&tenant_id, expired);
        }
        // An ask raises its tenant's counter before its entry exists and lowers it after the
        // entry is gone, so a zero counter has no entry that could still need it.
        self.per_tenant.retain(|_, in_flight| *in_flight > 0);
        count
    }

    /// Returns the current number of in-flight asks.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no ask is in flight.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Starts the background sweep (every `GC_INTERVAL`); call once at node startup.
    ///
    /// The task holds only a weak reference, so it ends with the last owner of `pending`
    /// instead of keeping the table alive forever.
    pub fn start_gc(pending: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let pending = Arc::downgrade(pending);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(GC_INTERVAL);
            loop {
                interval.tick().await;
                let Some(this) = pending.upgrade() else {
                    return;
                };
                let swept = this.sweep_expired();
                if swept > 0 {
                    if tracing::enabled!(tracing::Level::DEBUG) {
                        tracing::debug!(
                            swept,
                            remaining = this.entries.len(),
                            "PendingAsks: swept expired entries"
                        );
                    }
                    metrics::counter!("plexspaces_actor_pending_asks_expired_total")
                        .increment(swept as u64);
                }
                metrics::gauge!("plexspaces_actor_pending_asks_inflight")
                    .set(this.entries.len() as f64);
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_proto::common::v1::Message;

    fn make_reply(correlation_id: &str) -> Message {
        Message {
            id: "reply-1".to_string(),
            correlation_id: correlation_id.to_string(),
            message_type: "reply".to_string(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn register_and_resolve_delivers_message() {
        let pa = PendingAsks::new(Duration::from_secs(5));
        let rx = pa
            .register("corr-1".to_string(), "t1", Duration::from_secs(5))
            .unwrap();
        let reply = make_reply("corr-1");
        assert!(pa.resolve("corr-1", "t1", reply));
        let received = rx.await.expect("should receive reply");
        assert_eq!(received.correlation_id, "corr-1");
    }

    #[tokio::test]
    async fn resolve_returns_false_for_unknown_correlation() {
        let pa = PendingAsks::new(Duration::from_secs(5));
        let reply = make_reply("no-such-id");
        assert!(!pa.resolve("no-such-id", "t1", reply));
    }

    #[tokio::test]
    async fn cancel_removes_entry() {
        let pa = PendingAsks::new(Duration::from_secs(5));
        let _rx = pa
            .register("corr-2".to_string(), "t1", Duration::from_secs(5))
            .unwrap();
        assert_eq!(pa.len(), 1);
        pa.cancel("corr-2");
        assert_eq!(pa.len(), 0);
    }

    #[tokio::test]
    async fn sweep_expired_removes_timed_out_entries() {
        let pa = PendingAsks::new(Duration::from_secs(5));
        // expires_at = Instant::now() + 0 — immediately in the past.
        // Any subsequent Instant::now() satisfies expires_at <= now.
        let _rx = pa
            .register("expired".to_string(), "t1", Duration::ZERO)
            .unwrap();
        let swept = pa.sweep_expired();
        assert_eq!(swept, 1);
        assert_eq!(pa.len(), 0);
    }

    #[tokio::test]
    async fn sweep_keeps_non_expired_entries() {
        let pa = PendingAsks::new(Duration::from_secs(5));
        let _rx = pa
            .register("live".to_string(), "t1", Duration::from_secs(60))
            .unwrap();
        let swept = pa.sweep_expired();
        assert_eq!(swept, 0);
        assert_eq!(pa.len(), 1);
    }

    #[tokio::test]
    async fn independent_asks_do_not_interfere() {
        // Two concurrent asks with distinct correlation IDs must be fully independent.
        let pa = PendingAsks::new(Duration::from_secs(5));
        let _rx_a = pa
            .register("corr-a".to_string(), "t1", Duration::from_secs(5))
            .unwrap();
        let rx_b = pa
            .register("corr-b".to_string(), "t1", Duration::from_secs(5))
            .unwrap();

        // Resolving corr-b must not affect corr-a.
        assert!(pa.resolve("corr-b", "t1", make_reply("corr-b")));
        assert_eq!(pa.len(), 1, "corr-a should still be pending");

        let received = rx_b.await.expect("corr-b should be delivered");
        assert_eq!(received.correlation_id, "corr-b");
    }

    #[tokio::test]
    async fn a_correlation_id_in_flight_is_refused_and_the_first_ask_is_untouched() {
        let pa = PendingAsks::new(Duration::from_secs(5));
        let rx = pa
            .register("corr-d".to_string(), "t1", Duration::from_secs(5))
            .unwrap();

        let second = pa.register("corr-d".to_string(), "t2", Duration::from_secs(5));

        assert_eq!(second.unwrap_err(), RegisterError::DuplicateCorrelationId);
        assert_eq!(pa.len(), 1);
        assert!(pa.resolve("corr-d", "t1", make_reply("corr-d")));
        assert_eq!(
            rx.await
                .expect("the first ask still gets its reply")
                .correlation_id,
            "corr-d"
        );
    }

    #[tokio::test]
    async fn resolve_is_idempotent_for_same_key() {
        // Second resolve on the same key returns false (entry already removed).
        let pa = PendingAsks::new(Duration::from_secs(5));
        let _rx = pa
            .register("corr-x".to_string(), "t1", Duration::from_secs(5))
            .unwrap();
        assert!(pa.resolve("corr-x", "t1", make_reply("corr-x")));
        assert!(!pa.resolve("corr-x", "t1", make_reply("corr-x")));
    }

    #[tokio::test]
    async fn a_reply_from_another_tenant_is_dropped_and_the_ask_stays_pending() {
        let pa = PendingAsks::new(Duration::from_secs(5));
        let mut rx = pa
            .register("corr-t".to_string(), "t1", Duration::from_secs(5))
            .unwrap();

        assert!(
            !pa.resolve("corr-t", "t2", make_reply("corr-t")),
            "forged reply"
        );
        assert_eq!(pa.len(), 1, "the ask is still waiting");
        assert!(matches!(
            rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));

        assert!(pa.resolve("corr-t", "t1", make_reply("corr-t")));
        assert_eq!(rx.await.expect("reply").correlation_id, "corr-t");
    }

    #[tokio::test]
    async fn a_tenant_cannot_have_more_than_the_cap_in_flight_and_others_are_unaffected() {
        let pa = PendingAsks::new(Duration::from_secs(5));
        let mut held = Vec::new();
        for n in 0..MAX_PENDING_ASKS_PER_TENANT {
            held.push(
                pa.register(format!("c{n}"), "greedy", Duration::from_secs(60))
                    .unwrap(),
            );
        }

        assert_eq!(
            pa.register("one-more".to_string(), "greedy", Duration::from_secs(60))
                .unwrap_err(),
            RegisterError::TooManyPending
        );
        assert!(pa
            .register("other".to_string(), "modest", Duration::from_secs(60))
            .is_ok());

        // A reply, a cancel and an expiry each free a slot.
        assert!(pa.resolve("c0", "greedy", make_reply("c0")));
        pa.cancel("c1");
        assert!(pa
            .register("again-1".to_string(), "greedy", Duration::ZERO)
            .is_ok());
        assert!(pa
            .register("again-2".to_string(), "greedy", Duration::from_secs(60))
            .is_ok());
        assert_eq!(
            pa.register("again-3".to_string(), "greedy", Duration::from_secs(60))
                .unwrap_err(),
            RegisterError::TooManyPending
        );
        assert_eq!(pa.sweep_expired(), 1);
        assert!(pa
            .register("again-4".to_string(), "greedy", Duration::from_secs(60))
            .is_ok());
        drop(held);
    }

    #[test]
    fn default_timeout_is_thirty_seconds_without_a_value_and_the_value_in_ms_otherwise() {
        assert_eq!(
            parse_default_timeout(None),
            Duration::from_secs(30),
            "default when var absent"
        );
        assert_eq!(
            parse_default_timeout(Some("5000")),
            Duration::from_secs(5),
            "reads env var"
        );
        assert_eq!(
            parse_default_timeout(Some("not-a-number")),
            Duration::from_secs(30),
            "default when var invalid"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_entry_expires_exactly_when_its_timeout_has_elapsed() {
        let pa = PendingAsks::new(Duration::from_secs(5));
        let _rx = pa
            .register("timed".to_string(), "t1", Duration::from_secs(10))
            .unwrap();

        tokio::time::advance(Duration::from_secs(10) - Duration::from_millis(1)).await;
        assert_eq!(pa.sweep_expired(), 0, "still within its timeout");
        assert_eq!(pa.len(), 1);

        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(pa.sweep_expired(), 1, "expired at the deadline");
        assert!(pa.is_empty());
        assert!(
            !pa.resolve("timed", "t1", make_reply("timed")),
            "a late reply finds no entry"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_gc_task_sweeps_expired_asks_and_keeps_live_ones() {
        let pending = Arc::new(PendingAsks::new(Duration::from_secs(5)));
        let _expired = pending
            .register("old".to_string(), "t1", GC_INTERVAL)
            .unwrap();
        let _live = pending
            .register("new".to_string(), "t1", GC_INTERVAL * 10)
            .unwrap();
        let gc = PendingAsks::start_gc(&pending);

        // The interval's first tick is immediate and the entry is not yet due; the second is
        // at GC_INTERVAL, when it is.
        tokio::time::advance(GC_INTERVAL).await;
        while pending.len() > 1 {
            tokio::task::yield_now().await;
        }

        assert!(
            pending.resolve("new", "t1", make_reply("new")),
            "the live ask survives the sweep"
        );
        gc.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn the_gc_task_ends_when_the_last_owner_drops_the_table() {
        let pending = Arc::new(PendingAsks::new(Duration::from_secs(5)));
        let gc = PendingAsks::start_gc(&pending);
        drop(pending);

        tokio::time::advance(GC_INTERVAL).await;

        gc.await
            .expect("the GC task ends instead of keeping the table alive");
    }

    #[tokio::test]
    async fn is_empty_follows_the_in_flight_asks() {
        let pa = PendingAsks::new(Duration::from_secs(5));
        assert!(pa.is_empty());
        let _rx = pa
            .register("corr-1".to_string(), "t1", Duration::from_secs(5))
            .unwrap();
        assert!(!pa.is_empty());
        pa.cancel("corr-1");
        assert!(pa.is_empty());
    }
}
