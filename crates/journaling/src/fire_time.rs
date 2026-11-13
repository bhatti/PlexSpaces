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

//! Validation of fire times and alarm deadlines.
//!
//! ## Why
//! Fire times arrive as `google.protobuf.Timestamp` from facets, the WASM alarm host function
//! and storage rows, and are compared as Unix milliseconds. Converting with unchecked
//! arithmetic would wrap or panic on hostile values (`seconds * 1000` overflows `i64` for
//! seconds beyond about 9.2e15), so every producer and every backend goes through this one
//! checked conversion and reports a clear error instead.

use plexspaces_proto::prost_types::Timestamp;
use plexspaces_service_traits::{JournalError, JournalResult};

/// Latest accepted fire time in Unix seconds: the end of `google.protobuf.Timestamp`
/// (9999-12-31T23:59:59Z).
pub const MAX_FIRE_TIME_SECONDS: i64 = 253_402_300_799;

/// Validates `fire_time` and returns it in Unix milliseconds (sub-millisecond precision is
/// dropped, the resolution reminder storage compares at).
///
/// A valid fire time is at or after the Unix epoch, no later than
/// [`MAX_FIRE_TIME_SECONDS`], and has `nanos` in `0..1_000_000_000`.
///
/// # Errors
/// [`JournalError::Configuration`] naming the violated bound.
///
/// # Examples
/// ```
/// use plexspaces_journaling::validate_fire_time;
/// use plexspaces_proto::prost_types::Timestamp;
///
/// let ms = validate_fire_time(&Timestamp { seconds: 2, nanos: 5_000_000 }).unwrap();
/// assert_eq!(ms, 2005);
/// assert!(validate_fire_time(&Timestamp { seconds: i64::MAX, nanos: 0 }).is_err());
/// ```
pub fn validate_fire_time(fire_time: &Timestamp) -> JournalResult<u64> {
    let invalid = |reason: &str| {
        JournalError::Configuration(format!(
            "fire time {}s {}ns is invalid: {reason}",
            fire_time.seconds, fire_time.nanos
        ))
    };
    if !(0..1_000_000_000).contains(&fire_time.nanos) {
        return Err(invalid("nanos must be within 0..1_000_000_000"));
    }
    if fire_time.seconds < 0 {
        return Err(invalid("it is before the Unix epoch"));
    }
    if fire_time.seconds > MAX_FIRE_TIME_SECONDS {
        return Err(invalid("it is beyond year 9999"));
    }
    // Both bounds above make the arithmetic fit in u64; checked anyway so a future bound
    // change cannot reintroduce a silent wrap.
    u64::try_from(fire_time.seconds)
        .ok()
        .and_then(|s| s.checked_mul(1000))
        .and_then(|ms| ms.checked_add(u64::from(fire_time.nanos.unsigned_abs() / 1_000_000)))
        .ok_or_else(|| invalid("it does not fit in milliseconds"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(seconds: i64, nanos: i32) -> Timestamp {
        Timestamp { seconds, nanos }
    }

    #[test]
    fn valid_times_convert_to_milliseconds() {
        assert_eq!(validate_fire_time(&ts(0, 0)).unwrap(), 0);
        assert_eq!(validate_fire_time(&ts(3, 999_999_999)).unwrap(), 3_999);
        assert_eq!(
            validate_fire_time(&ts(MAX_FIRE_TIME_SECONDS, 0)).unwrap(),
            MAX_FIRE_TIME_SECONDS as u64 * 1000
        );
    }

    #[test]
    fn out_of_range_times_are_rejected_with_a_clear_error() {
        for bad in [
            ts(-1, 0),
            ts(i64::MIN, 0),
            ts(i64::MAX, 0),
            ts(MAX_FIRE_TIME_SECONDS + 1, 0),
            ts(1, -1),
            ts(1, 1_000_000_000),
        ] {
            let error = validate_fire_time(&bad).unwrap_err();
            assert!(
                matches!(&error, JournalError::Configuration(m) if m.contains("invalid")),
                "{bad:?} gave {error:?}"
            );
        }
    }
}
