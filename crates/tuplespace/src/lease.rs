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

//! Leases that expire tuples automatically.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

/// Lease for automatic expiry
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord)]
pub struct Lease {
    /// Expiry time
    expires_at: DateTime<Utc>,
    /// Owner of the lease
    owner: Option<String>,
    /// Whether lease can be renewed
    renewable: bool,
}

impl Lease {
    /// Create a new lease with duration
    pub fn new(duration: Duration) -> Self {
        Lease {
            expires_at: Utc::now() + duration,
            owner: None,
            renewable: false,
        }
    }

    /// Create a renewable lease
    pub fn renewable(mut self) -> Self {
        self.renewable = true;
        self
    }

    /// Set lease owner
    pub fn with_owner(mut self, owner: String) -> Self {
        self.owner = Some(owner);
        self
    }

    /// Check if lease has expired
    pub fn is_expired(&self) -> bool {
        Utc::now() > self.expires_at
    }

    /// Check if lease is renewable
    pub fn is_renewable(&self) -> bool {
        self.renewable
    }

    /// Get expiration time
    pub fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }

    /// Get lease owner
    pub fn owner(&self) -> Option<&String> {
        self.owner.as_ref()
    }

    /// Renew the lease
    pub fn renew(&mut self, duration: Duration) -> Result<(), String> {
        if !self.renewable {
            return Err("Lease is not renewable".to_string());
        }
        self.expires_at = Utc::now() + duration;
        Ok(())
    }

    /// Get time-to-live in seconds (for Redis TTL)
    pub fn ttl_seconds(&self) -> usize {
        let now = Utc::now();
        if self.expires_at > now {
            let duration = self.expires_at - now;
            // Round up to nearest second to handle millisecond durations
            // If duration is 500ms, we want TTL of 1 second, not 0
            let seconds = duration.num_seconds();
            let millis = duration.num_milliseconds() % 1000;
            if millis > 0 && seconds >= 0 {
                (seconds + 1).max(0) as usize
            } else {
                seconds.max(0) as usize
            }
        } else {
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering;

    #[test]
    fn test_lease_ordering() {
        // Test Lease Ord and PartialOrd (lines 275-277)
        let lease1 = Lease::new(Duration::seconds(10));
        let lease2 = Lease::new(Duration::seconds(20));

        // lease2 expires later, so it should be greater than lease1
        assert!(lease1 < lease2);
        assert_eq!(lease1.partial_cmp(&lease2), Some(Ordering::Less));
        assert_eq!(lease1.cmp(&lease2), Ordering::Less);
    }

    #[test]
    fn test_lease_with_owner() {
        // Test Lease::with_owner (lines 302-304)
        let lease = Lease::new(Duration::seconds(10)).with_owner("actor-123".to_string());

        assert_eq!(lease.owner(), Some(&"actor-123".to_string()));
    }

    #[test]
    fn test_lease_renewal() {
        // Test Lease::renew (lines 323-325, 327-328)
        let mut lease = Lease::new(Duration::seconds(10)).renewable();
        let original_expires = lease.expires_at();

        // Should succeed for renewable lease
        assert!(lease.renew(Duration::seconds(20)).is_ok());
        assert!(lease.expires_at() > original_expires);

        // Test non-renewable lease
        let mut non_renewable = Lease::new(Duration::seconds(10));
        assert_eq!(
            non_renewable.renew(Duration::seconds(20)),
            Err("Lease is not renewable".to_string())
        );
    }

    #[test]
    fn test_lease_ttl_seconds() {
        // Test Lease::ttl_seconds (lines 343, 346)
        let lease = Lease::new(Duration::seconds(100));
        let ttl = lease.ttl_seconds();

        // TTL should be approximately 100 seconds (allow small timing difference)
        assert!(ttl >= 99 && ttl <= 100);
    }
}
