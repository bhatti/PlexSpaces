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
    if message.id.is_empty() {
        message.id = format!("req-{}", Ulid::new());
    } else if !message.id.starts_with("req-") && !message.id.starts_with("res-") {
        message.id = format!("req-{}", message.id);
    }
}
