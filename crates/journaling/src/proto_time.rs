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

//! Conversions from protobuf time types used by the timer and reminder facets.
//!
//! Both facets accept `google.protobuf.Duration` and `Timestamp` registrations; keeping the
//! conversion in one place guarantees they reject negative or out-of-range values alike.

use plexspaces_proto::prost_types;
use std::time::{Duration, SystemTime};

/// Converts an optional proto duration; `None` when absent, negative, or out of range.
pub(crate) fn duration_from_proto(duration: &Option<prost_types::Duration>) -> Option<Duration> {
    let d = duration.as_ref()?;
    let seconds = u64::try_from(d.seconds).ok()?;
    let nanos = u32::try_from(d.nanos).ok()?;
    Some(Duration::new(seconds, nanos))
}

/// Converts a duration to its proto form; durations beyond the proto range saturate.
pub(crate) fn duration_to_proto(duration: Duration) -> prost_types::Duration {
    prost_types::Duration {
        seconds: i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
        // subsec_nanos is always below 1_000_000_000, so it fits in i32.
        nanos: duration.subsec_nanos() as i32,
    }
}

/// Converts a proto timestamp; instants before the Unix epoch clamp to the epoch.
pub(crate) fn system_time_from_proto(timestamp: &prost_types::Timestamp) -> SystemTime {
    let seconds = u64::try_from(timestamp.seconds).unwrap_or(0);
    let nanos = u32::try_from(timestamp.nanos).unwrap_or(0);
    SystemTime::UNIX_EPOCH + Duration::new(seconds, nanos)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_converts_valid_values() {
        let d = Some(prost_types::Duration {
            seconds: 2,
            nanos: 500,
        });
        assert_eq!(duration_from_proto(&d), Some(Duration::new(2, 500)));
    }

    #[test]
    fn duration_round_trips_through_proto() {
        let original = Duration::new(7, 123);
        assert_eq!(
            duration_from_proto(&Some(duration_to_proto(original))),
            Some(original)
        );
        assert_eq!(duration_to_proto(Duration::MAX).seconds, i64::MAX);
    }

    #[test]
    fn duration_rejects_missing_and_negative() {
        assert_eq!(duration_from_proto(&None), None);
        let negative = Some(prost_types::Duration {
            seconds: -1,
            nanos: 0,
        });
        assert_eq!(duration_from_proto(&negative), None);
        let negative_nanos = Some(prost_types::Duration {
            seconds: 0,
            nanos: -5,
        });
        assert_eq!(duration_from_proto(&negative_nanos), None);
    }

    #[test]
    fn timestamp_round_trips_and_clamps() {
        let ts = prost_types::Timestamp {
            seconds: 10,
            nanos: 7,
        };
        assert_eq!(
            system_time_from_proto(&ts),
            SystemTime::UNIX_EPOCH + Duration::new(10, 7)
        );
        let before_epoch = prost_types::Timestamp {
            seconds: -3,
            nanos: 0,
        };
        assert_eq!(
            system_time_from_proto(&before_epoch),
            SystemTime::UNIX_EPOCH
        );
    }
}
