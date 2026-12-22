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

//! Provider abstraction over tuplespace backends, with a capability map.
//!
//! Capabilities are intrinsic to a provider (it is Redis or SQLite, never both), unlike actor
//! facets, which stack. Each provider instance is scoped to one tenant and namespace, so
//! tenants never see each other's tuples.

use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::Arc;

use crate::{Pattern, PatternField, Tuple, TupleSpaceError, TupleSpaceStats};

/// A tuplespace backend scoped to one tenant and namespace.
///
/// `capabilities()` is a string map so new keys need no trait change. Keys in use:
/// `storage` (redis, sqlite, memory, postgresql), `storage.persistent` / `storage.distributed`
/// ("true"/"false"), `replication` (none, eventual, strong, quorum), `replication.factor`,
/// `leases` / `transactions` ("enabled"/"disabled") and `indexing` (none, pattern, spatial).
/// [`CapabilityHelpers`] reads them.
#[async_trait]
pub trait TupleSpaceProvider: Send + Sync {
    /// Fixed for the provider's lifetime; callers may cache it.
    fn capabilities(&self) -> HashMap<String, String>;

    /// Tenant boundary: tuples are never visible across tenants.
    fn tenant(&self) -> &str;

    /// Namespace within the tenant (for example production vs staging).
    fn namespace(&self) -> &str;

    /// All tuples matching `pattern`, without removing them; empty if none.
    async fn read(&self, pattern: &Pattern) -> Result<Vec<Tuple>, TupleSpaceError>;

    /// Inserts one tuple; replication follows the provider's `replication` capability.
    async fn write(&self, tuple: Tuple) -> Result<(), TupleSpaceError>;

    /// Writes every tuple or none.
    ///
    /// Required, with no looping default: a provider must state how it commits a batch, so a
    /// new provider cannot silently lose the all-or-nothing promise `TupleService.Write` makes.
    async fn write_batch(&self, tuples: Vec<Tuple>) -> Result<(), TupleSpaceError>;

    /// Atomically removes and returns the first match, or `None`. Does not wait for a match.
    async fn take(&self, pattern: &Pattern) -> Result<Option<Tuple>, TupleSpaceError>;

    /// Number of tuples matching `pattern`. The default reads them all, so providers with a cheaper
    /// count should override it.
    async fn count(&self, pattern: &Pattern) -> Result<usize, TupleSpaceError> {
        let tuples = self.read(pattern).await?;
        Ok(tuples.len())
    }

    /// Removes tuples past their TTL and returns how many; a no-op unless `leases` is enabled.
    async fn cleanup_expired(&self) -> Result<usize, TupleSpaceError> {
        Ok(0)
    }

    /// Removes every tuple in this scope. The default takes one at a time, so override it for
    /// large spaces.
    async fn clear(&self) -> Result<(), TupleSpaceError> {
        let wildcard_pattern = Pattern::new(vec![PatternField::Wildcard]);
        while self.take(&wildcard_pattern).await?.is_some() {}
        Ok(())
    }

    /// Operation counts and size; the default returns zeros, so providers should override it.
    async fn stats(&self) -> Result<TupleSpaceStats, TupleSpaceError> {
        Ok(TupleSpaceStats::default())
    }
}

/// Typed readers over the capability map.
pub struct CapabilityHelpers;

impl CapabilityHelpers {
    /// True if `key` is present with exactly `value`.
    ///
    /// ```rust
    /// # use std::collections::HashMap;
    /// # use plexspaces_tuplespace::provider::CapabilityHelpers;
    /// let caps = HashMap::from([
    ///     ("storage".to_string(), "redis".to_string()),
    ///     ("leases".to_string(), "enabled".to_string()),
    /// ]);
    ///
    /// assert!(CapabilityHelpers::has_capability(&caps, "leases", "enabled"));
    /// assert!(!CapabilityHelpers::has_capability(&caps, "leases", "disabled"));
    /// ```
    pub fn has_capability(caps: &HashMap<String, String>, key: &str, value: &str) -> bool {
        caps.get(key).map(|v| v == value).unwrap_or(false)
    }

    /// Survives restarts.
    pub fn is_persistent(caps: &HashMap<String, String>) -> bool {
        Self::has_capability(caps, "storage.persistent", "true")
    }

    /// Shared across nodes.
    pub fn is_distributed(caps: &HashMap<String, String>) -> bool {
        Self::has_capability(caps, "storage.distributed", "true")
    }

    /// Supports tuple TTLs.
    pub fn supports_leases(caps: &HashMap<String, String>) -> bool {
        Self::has_capability(caps, "leases", "enabled")
    }

    /// Replication strategy, if declared.
    pub fn replication_strategy(caps: &HashMap<String, String>) -> Option<&str> {
        caps.get("replication").map(|s| s.as_str())
    }

    /// Backend name, if declared.
    pub fn storage_type(caps: &HashMap<String, String>) -> Option<&str> {
        caps.get("storage").map(|s| s.as_str())
    }
}

/// Owned provider.
pub type BoxedProvider = Box<dyn TupleSpaceProvider>;

/// Provider shared across tasks.
pub type SharedProvider = Arc<dyn TupleSpaceProvider>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_capability_helpers() {
        let caps = HashMap::from([
            ("storage".to_string(), "redis".to_string()),
            ("storage.persistent".to_string(), "true".to_string()),
            ("storage.distributed".to_string(), "true".to_string()),
            ("replication".to_string(), "eventual".to_string()),
            ("leases".to_string(), "enabled".to_string()),
        ]);

        assert!(CapabilityHelpers::is_persistent(&caps));
        assert!(CapabilityHelpers::is_distributed(&caps));
        assert!(CapabilityHelpers::supports_leases(&caps));
        assert_eq!(
            CapabilityHelpers::replication_strategy(&caps),
            Some("eventual")
        );
        assert_eq!(CapabilityHelpers::storage_type(&caps), Some("redis"));
    }

    #[test]
    fn test_in_memory_capabilities() {
        let caps = HashMap::from([
            ("storage".to_string(), "memory".to_string()),
            ("storage.persistent".to_string(), "false".to_string()),
            ("storage.distributed".to_string(), "false".to_string()),
            ("replication".to_string(), "none".to_string()),
            ("leases".to_string(), "enabled".to_string()),
        ]);

        assert!(!CapabilityHelpers::is_persistent(&caps));
        assert!(!CapabilityHelpers::is_distributed(&caps));
        assert_eq!(CapabilityHelpers::replication_strategy(&caps), Some("none"));
        assert_eq!(CapabilityHelpers::storage_type(&caps), Some("memory"));
    }
}
