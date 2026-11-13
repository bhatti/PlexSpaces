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

//! Time source for visibility timeouts.
//!
//! ## Purpose
//! A claim expires when the clock passes `claimed_at + visibility_timeout`. Backends that keep
//! claim state outside the process (SQL rows, Redis sorted sets) compare against a `now`
//! supplied by the claiming client, never the server's clock, so the same value is bound into
//! every statement. Tests inject [`ManualClock`] and advance it instead of sleeping.
//!
//! ## Architecture Context
//! Every queue backend takes an `Arc<dyn Clock>` (defaulting to [`SystemClock`]). In production
//! the clocks of all consumers of one channel must agree to within a small fraction of the
//! visibility timeout, as for any lease.

// Defined once in `plexspaces-common` and re-exported so `plexspaces_channel::Clock` paths and
// the `ManualClock` the channel tests inject keep resolving.
pub use plexspaces_common::clock::{Clock, ManualClock, SystemClock};

/// Test clock that follows tokio's (paused) time, so a blocked receive or a delivery that
/// sleeps virtual time ages the channel's claims by the same amount.
#[cfg(test)]
pub(crate) struct PausedClock(tokio::time::Instant);

#[cfg(test)]
impl PausedClock {
    /// A clock that reads the virtual time elapsed since now.
    pub(crate) fn start() -> Self {
        Self(tokio::time::Instant::now())
    }
}

#[cfg(test)]
impl Clock for PausedClock {
    fn now_ms(&self) -> i64 {
        1_700_000_000_000 + self.0.elapsed().as_millis() as i64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn system_clock_is_after_2020() {
        assert!(SystemClock.now_ms() > 1_577_836_800_000);
    }

    #[test]
    fn manual_clock_moves_only_when_advanced() {
        let clock = ManualClock::new();
        let start = clock.now_ms();
        assert_eq!(clock.now_ms(), start);
        clock.advance(Duration::from_millis(1500));
        assert_eq!(clock.now_ms(), start + 1500);
    }
}
