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

//! The count of requests the node is serving right now.
//!
//! Design decision: the count is one atomic here, not the `in_flight_requests` field of the
//! reporter's state. The server increments it when a request starts and decrements it when it
//! ends, so every request would otherwise take the write side of the state lock twice. A guard
//! ([`InFlightGuard`]) makes the decrement unconditional: it runs when the request finishes,
//! fails, or is cancelled by a dropped connection. Rejected alternative: the server keeps its own
//! counter and reports every change to the reporter (a lock and a possible publish per request,
//! and two counters to keep equal).
//!
//! Design decision: crossing the queue depth threshold is not published from here. The guard
//! drops synchronously and publishing is async; the probes read the live count, and watchers see
//! the change at the next evaluator run (about every 5 s). Rejected alternative: spawning a task
//! from `Drop` on every crossing.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::futures::Notified;
use tokio::sync::Notify;

/// Requests being served, shared by the server layer that counts them and the reporter that
/// reads the count for readiness and for the shutdown drain.
#[derive(Debug, Default)]
pub struct InFlightRequests {
    count: AtomicU64,
    /// Woken whenever the count drops to zero, so a draining shutdown waits instead of polling.
    drained: Notify,
}

impl InFlightRequests {
    /// Counts one more request until the returned guard is dropped.
    ///
    /// Ordering: `Relaxed`. The increment publishes no data to other threads; the count is only a
    /// tally, and the drain's `Acquire` load pairs with the `Release` decrement of the guard.
    /// Cost: one atomic add and one `Arc` clone, no lock, no allocation.
    pub fn begin(self: &Arc<Self>) -> InFlightGuard {
        self.count.fetch_add(1, Ordering::Relaxed);
        InFlightGuard {
            requests: Arc::clone(self),
        }
    }

    /// Requests being served right now.
    pub fn count(&self) -> u64 {
        self.count.load(Ordering::Acquire)
    }

    /// Completes the next time the count drops to zero. Enable it before reading the count, so
    /// a drain that finishes in between is not missed.
    pub(super) fn drained(&self) -> Notified<'_> {
        self.drained.notified()
    }
}

/// Keeps one request counted; dropping it ends the count.
#[derive(Debug)]
#[must_use = "the request is counted only while the guard is alive"]
pub struct InFlightGuard {
    requests: Arc<InFlightRequests>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        // Every decrement matches one `begin`, so the count cannot wrap. `Release` makes the
        // request's effects visible to the drain that reads zero with `Acquire`. One atomic
        // subtraction; `notify_waiters` takes no lock when nobody waits.
        let previous = self.requests.count.fetch_sub(1, Ordering::Release);
        if previous == 1 {
            self.requests.drained.notify_waiters();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_guard_counts_its_request_until_it_is_dropped() {
        let requests = Arc::new(InFlightRequests::default());
        let first = requests.begin();
        let second = requests.begin();
        assert_eq!(requests.count(), 2);

        drop(first);
        assert_eq!(requests.count(), 1);
        drop(second);
        assert_eq!(requests.count(), 0);
    }

    #[tokio::test]
    async fn the_last_guard_wakes_a_waiting_drain() {
        let requests = Arc::new(InFlightRequests::default());
        let guard = requests.begin();
        let drained = requests.drained();
        tokio::pin!(drained);
        drained.as_mut().enable();

        drop(guard);
        tokio::time::timeout(std::time::Duration::from_secs(30), drained)
            .await
            .expect("the last guard must wake the drain");
    }
}
