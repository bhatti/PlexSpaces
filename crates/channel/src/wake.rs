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

//! Adaptive wake-up for pollers that read a channel.
//!
//! # Purpose
//! A poller of a channel (mailbox pump, outbox relay, task worker) should not query the backend
//! while there is nothing to do, yet must start the moment work appears. It waits for an
//! in-process wake (`Notify`) and, as a safety net, re-reads after a delay that doubles while it
//! stays idle and drops back to [`IDLE_MIN`] when work appears. A wake can be lost (another node
//! enqueued into a shared database), so the delay is the correctness backstop, not the fast path.
//!
//! # Architecture Context
//! One implementation shared by the durable mailbox pump and the outbox relay. Every delay is
//! jittered by +-[`IDLE_JITTER`] so pollers started together drift apart instead of reading the
//! database in lockstep.
//!
//! # Examples
//! ```
//! use plexspaces_channel::wake::{AdaptiveIdle, IDLE_MIN};
//! use std::time::Duration;
//!
//! let mut idle = AdaptiveIdle::for_visibility(Duration::from_secs(30));
//! assert_eq!(idle.take(), IDLE_MIN);
//! assert_eq!(idle.take(), Duration::from_secs(1));
//! idle.reset();
//! assert_eq!(idle.take(), IDLE_MIN);
//! ```

use std::time::Duration;

use tokio::sync::{watch, Notify};

/// First idle re-read delay and the value a reset returns to (before jitter).
pub const IDLE_MIN: Duration = Duration::from_millis(500);
/// Smallest idle ceiling, for channels with a very short visibility timeout.
pub const IDLE_FLOOR: Duration = Duration::from_secs(1);
/// Largest idle re-read delay, whatever the visibility timeout.
pub const IDLE_CEILING: Duration = Duration::from_secs(30);
/// Idle delays are scaled by a factor in `1 - IDLE_JITTER ..= 1 + IDLE_JITTER`.
pub const IDLE_JITTER: f64 = 0.25;

/// Doubling idle delay: it starts at `start`, doubles on every [`take`](Self::take) up to
/// `ceiling`, and [`reset`](Self::reset) returns it to `start`.
#[derive(Debug, Clone)]
pub struct AdaptiveIdle {
    next: Duration,
    start: Duration,
    ceiling: Duration,
}

impl AdaptiveIdle {
    /// `start` is the first and post-reset delay; `ceiling` caps the doubling. A zero `start` is
    /// raised to one millisecond and a `ceiling` below `start` is raised to it, so a
    /// misconfiguration cannot make a poller busy-spin.
    pub fn new(start: Duration, ceiling: Duration) -> Self {
        let start = start.max(Duration::from_millis(1));
        Self {
            next: start,
            start,
            ceiling: ceiling.max(start),
        }
    }

    /// Ceiling = half the visibility timeout clamped to `IDLE_FLOOR..=IDLE_CEILING`, so a claim
    /// that expired is never missed by more than one wait; start = [`IDLE_MIN`] (or the ceiling
    /// if that is smaller).
    pub fn for_visibility(visibility: Duration) -> Self {
        let ceiling = (visibility / 2).clamp(IDLE_FLOOR, IDLE_CEILING);
        Self::new(IDLE_MIN.min(ceiling), ceiling)
    }

    /// The current delay, then double it (capped at the ceiling).
    pub fn take(&mut self) -> Duration {
        let current = self.next;
        self.next = (self.next * 2).min(self.ceiling);
        current
    }

    /// Work appeared: the next delay is `start` again.
    pub fn reset(&mut self) {
        self.next = self.start;
    }

    /// The cap of the doubling.
    pub fn ceiling(&self) -> Duration {
        self.ceiling
    }
}

/// `base` scaled by a factor in `1 - IDLE_JITTER ..= 1 + IDLE_JITTER`; `unit` is uniform in
/// `0.0..1.0`. The draw is a parameter so the arithmetic is testable without a RNG.
pub fn jittered(base: Duration, unit: f64) -> Duration {
    base.mul_f64(1.0 - IDLE_JITTER + 2.0 * IDLE_JITTER * unit)
}

/// Wait until woken, stopped, or the jittered idle delay passes. A wake resets the delay.
pub async fn wait_for_wake(
    idle: &mut AdaptiveIdle,
    wake: &Notify,
    stop: &mut watch::Receiver<bool>,
) {
    tokio::select! {
        () = wake.notified() => idle.reset(),
        _ = stop.wait_for(|stopped| *stopped) => {}
        () = tokio::time::sleep(jittered(idle.take(), rand::random())) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delay_doubles_to_its_ceiling_and_resets_to_start() {
        let mut idle = AdaptiveIdle::new(IDLE_MIN, Duration::from_secs(2));
        let delays: Vec<_> = (0..4).map(|_| idle.take()).collect();
        assert_eq!(
            delays,
            [
                Duration::from_millis(500),
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(2)
            ]
        );
        idle.reset();
        assert_eq!(idle.take(), IDLE_MIN);
    }

    #[test]
    fn first_and_post_reset_delay_stay_at_500ms_for_a_normal_visibility() {
        // Regression pin: the pump's first idle wait must not move to the 1 s floor.
        let mut idle = AdaptiveIdle::for_visibility(Duration::from_secs(30));
        assert_eq!(idle.take(), Duration::from_millis(500));
        idle.take();
        idle.reset();
        assert_eq!(idle.take(), Duration::from_millis(500));
    }

    #[test]
    fn construction_cannot_busy_spin() {
        let mut idle = AdaptiveIdle::new(Duration::ZERO, Duration::ZERO);
        assert_eq!(idle.take(), Duration::from_millis(1));
        let capped = AdaptiveIdle::new(Duration::from_secs(5), Duration::from_secs(1));
        assert_eq!(
            capped.ceiling(),
            Duration::from_secs(5),
            "ceiling never below start"
        );
    }

    #[test]
    fn jitter_spreads_delays_within_a_quarter_either_side() {
        let base = Duration::from_secs(4);
        assert_eq!(jittered(base, 0.0), Duration::from_secs(3));
        assert_eq!(jittered(base, 0.5), base);
        assert_eq!(jittered(base, 1.0), Duration::from_secs(5));
        assert!(jittered(base, 0.2) < jittered(base, 0.8));
    }

    #[test]
    fn the_ceiling_is_half_the_visibility_timeout_within_bounds() {
        let ceiling = |secs| AdaptiveIdle::for_visibility(Duration::from_secs(secs)).ceiling();
        assert_eq!(ceiling(30), Duration::from_secs(15));
        assert_eq!(ceiling(20), Duration::from_secs(10));
        assert_eq!(
            ceiling(0),
            IDLE_FLOOR,
            "a zero visibility clamps up to the floor"
        );
        assert_eq!(ceiling(1), IDLE_FLOOR);
        assert_eq!(
            ceiling(u32::MAX as u64),
            IDLE_CEILING,
            "an absurd visibility clamps down"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_wake_wins_over_the_sleep_and_resets_the_delay() {
        let wake = Notify::new();
        let (_tx, mut stop) = watch::channel(false);
        let mut idle = AdaptiveIdle::new(IDLE_MIN, Duration::from_secs(8));
        idle.take();
        idle.take();
        wake.notify_one();
        let before = tokio::time::Instant::now();
        wait_for_wake(&mut idle, &wake, &mut stop).await;
        assert_eq!(
            tokio::time::Instant::now(),
            before,
            "returned without sleeping"
        );
        assert_eq!(idle.take(), IDLE_MIN, "a wake resets the delay");
    }

    #[tokio::test(start_paused = true)]
    async fn stop_wins_over_the_sleep() {
        let wake = Notify::new();
        let (tx, mut stop) = watch::channel(false);
        let mut idle = AdaptiveIdle::new(Duration::from_secs(60), Duration::from_secs(60));
        tx.send(true).unwrap();
        let before = tokio::time::Instant::now();
        wait_for_wake(&mut idle, &wake, &mut stop).await;
        assert_eq!(tokio::time::Instant::now(), before);
    }

    #[tokio::test(start_paused = true)]
    async fn with_no_wake_the_jittered_delay_passes_and_the_next_one_doubles() {
        let wake = Notify::new();
        let (_tx, mut stop) = watch::channel(false);
        let mut idle = AdaptiveIdle::new(Duration::from_secs(4), Duration::from_secs(8));
        let before = tokio::time::Instant::now();
        wait_for_wake(&mut idle, &wake, &mut stop).await;
        let waited = before.elapsed();
        assert!(
            waited >= Duration::from_secs(3) && waited <= Duration::from_secs(5),
            "{waited:?}"
        );
        assert_eq!(idle.take(), Duration::from_secs(8));
    }
}
