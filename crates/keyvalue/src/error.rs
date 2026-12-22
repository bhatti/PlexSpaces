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

//! Error construction shared by the key-value backends.
//!
//! Backends return [`KeyValueStoreError`]; these helpers keep the mapping from backend errors
//! in one place so each call site only names the operation that failed.

use plexspaces_common::KeyValueStoreError;
#[cfg(any(
    feature = "sql-backend",
    feature = "redis-backend",
    feature = "ddb-backend",
    feature = "blob-backend"
))]
use plexspaces_common::{RequestContext, RequestContextExt};
#[cfg(any(
    feature = "sql-backend",
    feature = "redis-backend",
    feature = "ddb-backend",
    feature = "blob-backend"
))]
use std::fmt::Display;

#[cfg(any(
    feature = "sql-backend",
    feature = "redis-backend",
    feature = "ddb-backend",
    feature = "blob-backend"
))]
/// Maps a backend error to [`KeyValueStoreError::StorageError`], prefixed with `context`.
pub(crate) fn storage_error<E: Display>(context: &'static str) -> impl Fn(E) -> KeyValueStoreError {
    move |e| KeyValueStoreError::StorageError(format!("{context}: {e}"))
}

/// Every key belongs to a tenant, so an operation without one is refused before it reaches the
/// backend, where an empty tenant would share one key space with every caller that forgot to
/// set it.
///
/// # Errors
/// [`KeyValueStoreError::TenantRequired`] when the context carries no tenant.
#[cfg(any(
    feature = "sql-backend",
    feature = "redis-backend",
    feature = "ddb-backend",
    feature = "blob-backend"
))]
pub(crate) fn require_tenant(ctx: &RequestContext) -> Result<(), KeyValueStoreError> {
    if ctx.tenant_id().is_empty() {
        return Err(KeyValueStoreError::TenantRequired);
    }
    Ok(())
}

/// A configuration problem (missing section, backend not compiled in).
pub(crate) fn config_error(message: impl Into<String>) -> KeyValueStoreError {
    KeyValueStoreError::StorageError(format!("configuration: {}", message.into()))
}

#[cfg(any(
    feature = "sql-backend",
    feature = "redis-backend",
    feature = "ddb-backend",
    feature = "blob-backend"
))]
/// Decodes a stored counter (8-byte big-endian `i64`).
pub(crate) fn decode_counter(bytes: &[u8]) -> Result<i64, KeyValueStoreError> {
    let array: [u8; 8] = bytes.try_into().map_err(|_| {
        KeyValueStoreError::SerializationError(format!(
            "expected an 8-byte counter, found {} bytes",
            bytes.len()
        ))
    })?;
    Ok(i64::from_be_bytes(array))
}

#[cfg(any(
    feature = "sql-backend",
    feature = "redis-backend",
    feature = "ddb-backend",
    feature = "blob-backend"
))]
/// The error for a counter that would leave the `i64` range. It is a [`KeyValueStoreError::SerializationError`]
/// (the stored value cannot take the update) so callers see a precondition failure, not a storage fault.
pub(crate) fn counter_overflow() -> KeyValueStoreError {
    KeyValueStoreError::SerializationError(COUNTER_OVERFLOW.to_string())
}

#[cfg(any(
    feature = "sql-backend",
    feature = "redis-backend",
    feature = "ddb-backend",
    feature = "blob-backend"
))]
/// Message of [`counter_overflow`]; the Redis script uses the same text for its error reply.
pub(crate) const COUNTER_OVERFLOW: &str = "counter overflow";

#[cfg(feature = "redis-backend")]
/// Seconds a TTL lasts, rounded up so sub-second TTLs are not already expired; zero stays zero.
pub(crate) fn ttl_secs(ttl: std::time::Duration) -> u64 {
    ttl.as_secs() + u64::from(ttl.subsec_nanos() > 0)
}

#[cfg(any(
    feature = "sql-backend",
    feature = "ddb-backend",
    feature = "blob-backend"
))]
/// Epoch second at which a TTL starting now ends, rounded up so the key lives at least `ttl`
/// (clocks tick in whole seconds, so truncating "now" would shorten it by up to a second). A
/// zero TTL ends now, i.e. is already expired.
pub(crate) fn expiry_epoch_secs(ttl: std::time::Duration) -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let end = if ttl.is_zero() {
        now.as_secs()
    } else {
        (now + ttl).as_secs() + u64::from((now + ttl).subsec_nanos() > 0)
    };
    i64::try_from(end).unwrap_or(i64::MAX)
}

#[cfg(all(
    test,
    any(
        feature = "sql-backend",
        feature = "redis-backend",
        feature = "ddb-backend",
        feature = "blob-backend"
    )
))]
mod tests {
    use super::*;
    use std::time::Duration;

    #[cfg(any(
        feature = "sql-backend",
        feature = "redis-backend",
        feature = "ddb-backend",
        feature = "blob-backend"
    ))]
    #[test]
    fn counters_round_trip_and_reject_other_lengths() {
        assert_eq!(decode_counter(&(-7i64).to_be_bytes()).unwrap(), -7);
        assert!(matches!(
            decode_counter(b"abc"),
            Err(KeyValueStoreError::SerializationError(m)) if m == "expected an 8-byte counter, found 3 bytes"
        ));
    }

    #[test]
    fn counter_overflow_is_not_a_storage_fault() {
        assert!(
            matches!(counter_overflow(), KeyValueStoreError::SerializationError(m) if m == COUNTER_OVERFLOW)
        );
    }

    #[cfg(any(
        feature = "sql-backend",
        feature = "ddb-backend",
        feature = "blob-backend"
    ))]
    #[test]
    fn expiry_is_at_least_the_ttl_away_and_zero_is_now() {
        let now = chrono::Utc::now().timestamp();
        assert!(expiry_epoch_secs(Duration::from_secs(1)) >= now + 1);
        assert!(expiry_epoch_secs(Duration::ZERO) <= chrono::Utc::now().timestamp());
    }

    #[cfg(feature = "redis-backend")]
    #[test]
    fn ttl_rounds_up_to_whole_seconds() {
        assert_eq!(ttl_secs(Duration::ZERO), 0);
        assert_eq!(ttl_secs(Duration::from_millis(1)), 1);
        assert_eq!(ttl_secs(Duration::from_millis(1500)), 2);
        assert_eq!(ttl_secs(Duration::from_secs(3)), 3);
    }
}
