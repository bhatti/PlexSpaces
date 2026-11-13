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

//! Exponential backoff with decorrelated jitter, used by the registry for database fallback.

use std::time::Duration;

use rand::Rng;

/// Exponential backoff with decorrelated jitter for DB operations
///
/// ## Algorithm
/// Uses decorrelated jitter from AWS Architecture Blog:
/// `sleep = min(cap, random_between(base, sleep * 3))`
///
/// This provides better distribution than full jitter while maintaining
/// the exponential backoff property.
///
/// ## Performance
/// - O(1) time and space per operation
/// - No allocations
/// - Thread-safe (can be cloned)
#[derive(Debug, Clone)]
pub struct ExponentialBackoff {
    /// Base delay
    base: Duration,
    /// Maximum delay cap
    cap: Duration,
    /// Current sleep duration
    current: Duration,
    /// Current attempt number
    attempt: u32,
    /// Maximum attempts (0 = unlimited)
    max_attempts: u32,
}

impl ExponentialBackoff {
    /// Create new backoff with defaults suitable for DB operations
    ///
    /// Defaults:
    /// - Base: 100ms
    /// - Cap: 30s
    /// - Max attempts: 10
    pub fn new() -> Self {
        Self {
            base: Duration::from_millis(100),
            cap: Duration::from_secs(30),
            current: Duration::from_millis(100),
            attempt: 0,
            max_attempts: 10,
        }
    }

    /// Create with custom parameters
    pub fn with_params(base: Duration, cap: Duration, max_attempts: u32) -> Self {
        Self {
            base,
            cap,
            current: base,
            attempt: 0,
            max_attempts,
        }
    }

    /// Get next backoff duration with decorrelated jitter
    ///
    /// Returns None if max attempts exceeded
    pub fn next_backoff(&mut self) -> Option<Duration> {
        if self.max_attempts > 0 && self.attempt >= self.max_attempts {
            return None;
        }

        self.attempt += 1;

        // Decorrelated jitter: sleep = min(cap, random_between(base, sleep * 3))
        let mut rng = rand::thread_rng();
        let min_sleep = self.base.as_millis() as u64;
        let max_sleep = (self.current.as_millis() as u64).saturating_mul(3);

        let jittered = if max_sleep > min_sleep {
            rng.gen_range(min_sleep..=max_sleep)
        } else {
            min_sleep
        };

        self.current = Duration::from_millis(jittered).min(self.cap);
        Some(self.current)
    }

    /// Reset backoff state
    #[inline]
    pub fn reset(&mut self) {
        self.current = self.base;
        self.attempt = 0;
    }

    /// Get current attempt number
    #[inline]
    pub fn attempts(&self) -> u32 {
        self.attempt
    }

    /// Check if max attempts reached
    #[inline]
    pub fn is_exhausted(&self) -> bool {
        self.max_attempts > 0 && self.attempt >= self.max_attempts
    }
}

impl Default for ExponentialBackoff {
    fn default() -> Self {
        Self::new()
    }
}
