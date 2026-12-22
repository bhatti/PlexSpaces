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

//! Helper functions for working with proto types

use crate::{BlobError, BlobResult};
use chrono::{DateTime, Datelike, Duration, Utc};
use object_store::path::Path as ObjectPath;
use plexspaces_common::{key_segment, RequestContext, RequestContextExt};
use plexspaces_proto::storage::v1::BlobMetadata;
use prost_types::Timestamp;

/// Every blob belongs to a tenant, so a call without one is refused before it reaches storage,
/// where an empty tenant would share one key space with every other caller that forgot to set it.
///
/// # Errors
/// [`BlobError::Unauthenticated`] when the context carries no tenant.
pub(crate) fn require_tenant(ctx: &RequestContext) -> BlobResult<()> {
    if ctx.tenant_id().is_empty() {
        return Err(BlobError::Unauthenticated(
            "blob access requires a tenant_id".to_string(),
        ));
    }
    Ok(())
}

/// Convert chrono DateTime to prost Timestamp
pub fn datetime_to_timestamp(dt: DateTime<Utc>) -> Timestamp {
    Timestamp {
        seconds: dt.timestamp(),
        nanos: dt.timestamp_subsec_nanos() as i32,
    }
}

/// Instant `after` from `now`, for an expiry requested by a client.
///
/// # Errors
/// [`BlobError::InvalidInput`] when `after` is negative or so large that the instant is not
/// representable as a four-digit-year timestamp (the metadata stores RFC 3339 text). Client
/// input can never make this panic.
pub fn expiry_from(now: DateTime<Utc>, after: Duration) -> BlobResult<DateTime<Utc>> {
    if after < Duration::zero() {
        return Err(BlobError::InvalidInput(
            "expiration must not be negative".to_string(),
        ));
    }
    now.checked_add_signed(after)
        .filter(|at| at.year() <= 9999)
        .ok_or_else(|| BlobError::InvalidInput("expiration is too far in the future".to_string()))
}

/// Convert a client-supplied protobuf duration to a [`Duration`].
///
/// # Errors
/// [`BlobError::InvalidInput`] when the duration is negative or out of range.
pub fn duration_from_proto(d: &prost_types::Duration) -> BlobResult<Duration> {
    let out_of_range = || BlobError::InvalidInput("duration is out of range".to_string());
    if d.seconds < 0 || d.nanos < 0 {
        return Err(BlobError::InvalidInput(
            "duration must not be negative".to_string(),
        ));
    }
    Duration::try_seconds(d.seconds)
        .and_then(|secs| secs.checked_add(&Duration::nanoseconds(i64::from(d.nanos))))
        .ok_or_else(out_of_range)
}

/// Convert prost Timestamp to chrono DateTime
pub fn timestamp_to_datetime(ts: Option<Timestamp>) -> Option<DateTime<Utc>> {
    ts.map(|t| DateTime::from_timestamp(t.seconds, t.nanos as u32).unwrap_or_else(Utc::now))
}

/// Object-store path of a blob: `{prefix}/{tenant}/{namespace}/{blob_id}`.
///
/// Tenant and namespace are encoded with [`key_segment`], so a value containing `/` (or `.`/`..`
/// style traversal) can never alias another scope's path. An empty namespace is its own scope and
/// contributes no segment; the resulting path is one segment shorter than any non-empty
/// namespace's, so the two can never collide.
pub fn get_storage_path(metadata: &BlobMetadata, prefix: &str) -> ObjectPath {
    let mut path = String::from(prefix.trim_end_matches('/'));
    path.push('/');
    path.push_str(&key_segment(&metadata.tenant_id));
    if !metadata.namespace.is_empty() {
        path.push('/');
        path.push_str(&key_segment(&metadata.namespace));
    }
    path.push('/');
    path.push_str(&key_segment(&metadata.blob_id));
    ObjectPath::from(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proto(seconds: i64, nanos: i32) -> prost_types::Duration {
        prost_types::Duration { seconds, nanos }
    }

    #[test]
    fn blob_access_requires_a_tenant() {
        let without = RequestContext::new_without_auth(String::new(), "ns".to_string());
        assert!(matches!(
            require_tenant(&without),
            Err(BlobError::Unauthenticated(_))
        ));
        let with = RequestContext::new_without_auth("acme".to_string(), String::new());
        assert!(require_tenant(&with).is_ok());
    }

    #[test]
    fn proto_duration_converts_seconds_and_nanos() {
        let d = duration_from_proto(&proto(2, 500)).unwrap();
        assert_eq!(d, Duration::seconds(2) + Duration::nanoseconds(500));
    }

    #[test]
    fn proto_duration_rejects_out_of_range_and_negative_values() {
        for d in [
            proto(i64::MAX, 0),
            proto(i64::MIN, 0),
            proto(-1, 0),
            proto(1, -1),
        ] {
            assert!(
                matches!(duration_from_proto(&d), Err(BlobError::InvalidInput(_))),
                "{d:?}"
            );
        }
    }

    #[test]
    fn expiry_is_checked_against_overflow_and_negative_input() {
        let now = Utc::now();
        assert_eq!(
            expiry_from(now, Duration::hours(1)).unwrap(),
            now + Duration::hours(1)
        );
        assert_eq!(expiry_from(now, Duration::zero()).unwrap(), now);
        for after in [
            Duration::seconds(-1),
            Duration::seconds(i64::MAX / 1000),
            Duration::days(365 * 8000),
        ] {
            assert!(
                matches!(expiry_from(now, after), Err(BlobError::InvalidInput(_))),
                "{after:?}"
            );
        }
    }
}
