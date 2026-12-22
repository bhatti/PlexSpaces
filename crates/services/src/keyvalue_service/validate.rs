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

//! Request limits of `keyvalue.proto` (`buf.validate`), enforced at the gRPC boundary.
//!
//! The service calls these after authentication and before touching the store, so the limits in
//! the proto and the code agree: keys 1..=1024 bytes, prefixes up to 1024 bytes, request ids up
//! to 40 characters, MultiGet/MultiPut 1..=1000 entries, and a PutWithTtl ttl of 1 second to
//! 30 days. Every violation is `INVALID_ARGUMENT`.

use plexspaces_proto::keyvalue::v1::KeyValuePair;
use std::time::Duration;
use tonic::Status;

const MAX_KEY_BYTES: usize = 1024;
const MAX_REQUEST_ID_CHARS: usize = 40;
const MAX_BATCH: usize = 1000;
const MIN_TTL: Duration = Duration::from_secs(1);
const MAX_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// A client-chosen correlation id: at most 40 characters.
pub(super) fn request_id(id: &str) -> Result<(), Status> {
    if id.chars().count() > MAX_REQUEST_ID_CHARS {
        return Err(Status::invalid_argument(format!(
            "request_id must be at most {MAX_REQUEST_ID_CHARS} characters"
        )));
    }
    Ok(())
}

/// A key: 1..=1024 bytes.
pub(super) fn key(key: &str) -> Result<(), Status> {
    if key.is_empty() || key.len() > MAX_KEY_BYTES {
        return Err(Status::invalid_argument(format!(
            "key must be 1 to {MAX_KEY_BYTES} bytes, got {}",
            key.len()
        )));
    }
    Ok(())
}

/// A list prefix: up to 1024 bytes (empty lists everything).
pub(super) fn prefix(prefix: &str) -> Result<(), Status> {
    if prefix.len() > MAX_KEY_BYTES {
        return Err(Status::invalid_argument(format!(
            "prefix must be at most {MAX_KEY_BYTES} bytes, got {}",
            prefix.len()
        )));
    }
    Ok(())
}

fn batch_size(len: usize) -> Result<(), Status> {
    if len == 0 || len > MAX_BATCH {
        return Err(Status::invalid_argument(format!(
            "a batch must have 1 to {MAX_BATCH} entries, got {len}"
        )));
    }
    Ok(())
}

/// The keys of a MultiGet: 1..=1000 valid keys.
pub(super) fn keys(keys: &[String]) -> Result<(), Status> {
    batch_size(keys.len())?;
    keys.iter().try_for_each(|k| key(k))
}

/// The pairs of a MultiPut: 1..=1000 entries with valid keys.
pub(super) fn pairs(pairs: &[KeyValuePair]) -> Result<(), Status> {
    batch_size(pairs.len())?;
    pairs.iter().try_for_each(|pair| key(&pair.key))
}

/// A PutWithTtl ttl: present, well formed, from 1 second to 30 days.
pub(super) fn ttl(ttl: Option<prost_types::Duration>) -> Result<Duration, Status> {
    let ttl = ttl.ok_or_else(|| Status::invalid_argument("ttl is required"))?;
    let secs = u64::try_from(ttl.seconds)
        .map_err(|_| Status::invalid_argument("ttl must not be negative"))?;
    let nanos = u32::try_from(ttl.nanos)
        .ok()
        .filter(|nanos| *nanos < 1_000_000_000)
        .ok_or_else(|| Status::invalid_argument("ttl nanos must be in 0..1_000_000_000"))?;
    let ttl = Duration::new(secs, nanos);
    if !(MIN_TTL..=MAX_TTL).contains(&ttl) {
        return Err(Status::invalid_argument(
            "ttl must be between 1 second and 30 days",
        ));
    }
    Ok(ttl)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tonic::Code;

    fn duration(seconds: i64, nanos: i32) -> Option<prost_types::Duration> {
        Some(prost_types::Duration { seconds, nanos })
    }

    #[test]
    fn keys_are_one_to_1024_bytes() {
        assert!(key("k").is_ok());
        assert!(key(&"k".repeat(1024)).is_ok());
        assert_eq!(key("").unwrap_err().code(), Code::InvalidArgument);
        assert_eq!(
            key(&"k".repeat(1025)).unwrap_err().code(),
            Code::InvalidArgument
        );
        // Bytes, not characters: 513 two-byte characters exceed the limit.
        assert_eq!(
            key(&"é".repeat(513)).unwrap_err().code(),
            Code::InvalidArgument
        );
        assert!(prefix("").is_ok());
        assert_eq!(
            prefix(&"p".repeat(1025)).unwrap_err().code(),
            Code::InvalidArgument
        );
    }

    #[test]
    fn request_ids_are_at_most_40_characters() {
        assert!(request_id(&"i".repeat(40)).is_ok());
        assert_eq!(
            request_id(&"i".repeat(41)).unwrap_err().code(),
            Code::InvalidArgument
        );
    }

    #[test]
    fn batches_have_one_to_1000_valid_entries() {
        let many = |n: usize| (0..n).map(|i| i.to_string()).collect::<Vec<_>>();
        assert!(keys(&many(1)).is_ok() && keys(&many(1000)).is_ok());
        assert_eq!(keys(&[]).unwrap_err().code(), Code::InvalidArgument);
        assert_eq!(keys(&many(1001)).unwrap_err().code(), Code::InvalidArgument);
        assert_eq!(
            keys(&["".to_string()]).unwrap_err().code(),
            Code::InvalidArgument
        );
        let pair = |k: &str| KeyValuePair {
            key: k.into(),
            value: vec![],
        };
        assert!(pairs(&[pair("a")]).is_ok());
        assert_eq!(pairs(&[]).unwrap_err().code(), Code::InvalidArgument);
        assert_eq!(
            pairs(&[pair("a"), pair("")]).unwrap_err().code(),
            Code::InvalidArgument
        );
        let too_many = many(1001).iter().map(|k| pair(k)).collect::<Vec<_>>();
        assert_eq!(pairs(&too_many).unwrap_err().code(), Code::InvalidArgument);
    }

    #[test]
    fn ttl_is_between_one_second_and_thirty_days() {
        assert_eq!(ttl(duration(1, 0)).unwrap(), Duration::from_secs(1));
        assert_eq!(ttl(duration(2_592_000, 0)).unwrap(), MAX_TTL);
        for bad in [
            None,
            duration(0, 999_999_999),
            duration(0, 0),
            duration(-1, 0),
            duration(1, -1),
            duration(1, 1_000_000_000),
            duration(2_592_000, 1),
            duration(i64::MAX, 0),
        ] {
            assert_eq!(ttl(bad).unwrap_err().code(), Code::InvalidArgument);
        }
    }
}
