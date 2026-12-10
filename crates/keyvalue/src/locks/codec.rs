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

//! Value conversions shared by the SQL, Redis and DynamoDB lock managers, which all store
//! expiry as epoch seconds and metadata as a JSON string.

use super::{LockError, LockResult};
use plexspaces_proto::prost_types::Timestamp;
use std::collections::HashMap;
use std::time::{Duration, SystemTime};

/// Epoch seconds as a `Timestamp`; a negative stored value is treated as the epoch.
pub(crate) fn timestamp(epoch_secs: i64) -> Timestamp {
    let secs = u64::try_from(epoch_secs).unwrap_or(0);
    Timestamp::from(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
}

/// Metadata as stored JSON; empty metadata is stored as nothing.
pub(crate) fn encode_metadata(metadata: &HashMap<String, String>) -> LockResult<Option<String>> {
    if metadata.is_empty() {
        return Ok(None);
    }
    serde_json::to_string(metadata)
        .map(Some)
        .map_err(|e| LockError::BackendError(format!("encode metadata: {e}")))
}

/// Inverse of [`encode_metadata`]; absent or empty text is empty metadata.
pub(crate) fn decode_metadata(stored: Option<&str>) -> LockResult<HashMap<String, String>> {
    match stored {
        Some(json) if !json.is_empty() => serde_json::from_str(json)
            .map_err(|e| LockError::BackendError(format!("invalid metadata json: {e}"))),
        _ => Ok(HashMap::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_round_trips_and_empty_is_nothing() {
        assert_eq!(encode_metadata(&HashMap::new()).unwrap(), None);
        let metadata = HashMap::from([("k".to_string(), "v".to_string())]);
        let stored = encode_metadata(&metadata).unwrap();
        assert_eq!(decode_metadata(stored.as_deref()).unwrap(), metadata);
        assert!(decode_metadata(Some("")).unwrap().is_empty());
        assert!(decode_metadata(None).unwrap().is_empty());
    }

    #[test]
    fn corrupt_metadata_is_an_error() {
        assert!(matches!(
            decode_metadata(Some("{not json")),
            Err(LockError::BackendError(m)) if m.starts_with("invalid metadata json: ")
        ));
    }

    #[test]
    fn negative_epoch_does_not_wrap() {
        assert_eq!(timestamp(-5).seconds, 0);
        assert_eq!(timestamp(42).seconds, 42);
    }
}
