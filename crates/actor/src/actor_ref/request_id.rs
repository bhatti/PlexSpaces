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

//! The `req-` id convention for request messages.

use plexspaces_proto::common::v1::Message;
use ulid::Ulid;

/// Marks `message` as a request: a missing id becomes a fresh `req-<ulid>`, and an id without a
/// `req-` or `res-` prefix gets the `req-` prefix. Ids that already carry a prefix are kept so
/// a reply (`res-`) is never relabelled.
pub(super) fn ensure_request_id(message: &mut Message) {
    mark_id(&mut message.id, "req-");
}

/// Gives `id` the kind `prefix` (`req-` or `res-`): an empty id becomes a fresh `{prefix}{ulid}`
/// and an id already marked `req-` or `res-` is kept, so the one rule serves requests and replies.
pub(crate) fn mark_id(id: &mut String, prefix: &str) {
    if id.is_empty() {
        *id = prefixed_ulid(prefix);
    } else if !id.starts_with("req-") && !id.starts_with("res-") {
        id.insert_str(0, prefix);
    }
}

/// `{prefix}{ulid}` in one allocation (`format!("{prefix}{}", Ulid::new())` allocates twice).
pub(crate) fn prefixed_ulid(prefix: &str) -> String {
    let mut buffer = [0u8; ulid::ULID_LEN];
    let encoded = Ulid::new().array_to_str(&mut buffer);
    let mut id = String::with_capacity(prefix.len() + encoded.len());
    id.push_str(prefix);
    id.push_str(encoded);
    id
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_id_becomes_a_req_ulid() {
        let mut message = Message::default();
        ensure_request_id(&mut message);
        let ulid = message.id.strip_prefix("req-").expect("req- prefix");
        assert!(Ulid::from_string(ulid).is_ok(), "{ulid} is a ULID");
    }

    #[test]
    fn an_id_keeps_its_req_or_res_prefix_and_otherwise_gains_req() {
        for (given, expected) in [("req-1", "req-1"), ("res-1", "res-1"), ("custom", "req-custom")] {
            let mut message = Message { id: given.to_string(), ..Default::default() };
            ensure_request_id(&mut message);
            assert_eq!(message.id, expected);
        }
    }

    #[test]
    fn prefixed_ulids_are_unique_and_prefixed() {
        let first = prefixed_ulid("res-");
        let second = prefixed_ulid("res-");
        assert_ne!(first, second);
        assert_eq!(first.len(), "res-".len() + ulid::ULID_LEN);
    }
}
