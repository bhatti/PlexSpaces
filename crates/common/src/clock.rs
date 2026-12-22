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

//! Wall-clock time source shared by every crate that compares timestamps.
//!
//! ## Purpose
//! Lease expiry (channel claims, reminder claims) and idle detection (virtual actor
//! passivation) all compare "now" against a stored timestamp. Taking the time from an injected
//! [`Clock`] lets tests move it with [`ManualClock`] instead of sleeping.
//!
//! ## Architecture Context
//! Lives in the lowest crate so that channel, journaling, actor and node share one definition.
//! Production code injects [`SystemClock`]; the time is wall-clock epoch milliseconds because
//! timestamps compared across nodes through storage must be meaningful on every node.

use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Wall-clock source in epoch milliseconds.
pub trait Clock: Send + Sync {
    /// Current time in milliseconds since the Unix epoch.
    ///
    /// Not monotonic: a wall clock can step backwards, so callers that subtract two readings
    /// must saturate rather than assume the result is non-negative.
    fn now_ms(&self) -> i64;
}

/// The system wall clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| {
                i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
            })
    }
}

/// A clock that only moves when told to, so deterministic tests advance it instead of
/// sleeping. Thread-safe: it can be shared through an `Arc` between the code under test and the
/// test body.
#[derive(Debug)]
pub struct ManualClock(AtomicI64);

impl ManualClock {
    /// Epoch time a [`ManualClock::new`] clock starts at: a fixed, plausible date.
    pub const DEFAULT_START_MS: i64 = 1_700_000_000_000;

    /// A clock showing [`Self::DEFAULT_START_MS`].
    pub fn new() -> Self {
        Self::at(Self::DEFAULT_START_MS)
    }

    /// A clock showing `now_ms` epoch milliseconds.
    pub fn at(now_ms: i64) -> Self {
        Self(AtomicI64::new(now_ms))
    }

    /// Moves the clock forward by `by`, saturating at `i64::MAX` milliseconds.
    pub fn advance(&self, by: Duration) {
        let by = i64::try_from(by.as_millis()).unwrap_or(i64::MAX);
        let _ = self
            .0
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |now| {
                Some(now.saturating_add(by))
            });
    }

    /// Sets the clock to `now_ms` epoch milliseconds; may move it backwards.
    pub fn set(&self, now_ms: i64) {
        self.0.store(now_ms, Ordering::SeqCst);
    }
}

impl Default for ManualClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn system_clock_is_after_2020() {
        assert!(SystemClock.now_ms() > 1_577_836_800_000);
    }

    #[test]
    fn manual_clock_moves_only_when_advanced() {
        let clock = ManualClock::new();
        let start = clock.now_ms();
        assert_eq!(start, ManualClock::DEFAULT_START_MS);
        assert_eq!(clock.now_ms(), start);
        clock.advance(Duration::from_millis(1500));
        assert_eq!(clock.now_ms(), start + 1500);
    }

    #[test]
    fn manual_clock_set_may_move_backwards() {
        let clock = ManualClock::at(10_000);
        clock.set(4_000);
        assert_eq!(clock.now_ms(), 4_000);
    }

    #[test]
    fn manual_clock_advance_saturates() {
        let clock = ManualClock::at(i64::MAX - 1);
        clock.advance(Duration::from_secs(1));
        assert_eq!(clock.now_ms(), i64::MAX);
    }

    #[test]
    fn manual_clock_is_shared_across_threads() {
        let clock = Arc::new(ManualClock::at(0));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let clock = Arc::clone(&clock);
                std::thread::spawn(move || {
                    for _ in 0..100 {
                        clock.advance(Duration::from_millis(1));
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(clock.now_ms(), 800);
    }
}
