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

//! Tests of the request id convention and ask error mapping.

use plexspaces_proto::common::v1::Message;

use crate::actor_ref::request_id::ensure_request_id;
use crate::actor_ref::ActorRefError;
use crate::actor_registry::ActorRegistryError;
use crate::ActorId;

fn message_with_id(id: &str) -> Message {
    Message {
        id: id.to_string(),
        ..Default::default()
    }
}

#[test]
fn missing_id_becomes_a_prefixed_ulid() {
    let mut message = message_with_id("");
    ensure_request_id(&mut message);
    let suffix = message.id.strip_prefix("req-").expect("req- prefix");
    assert_eq!(suffix.len(), 26, "ULID suffix expected, got {suffix}");
}

#[test]
fn unprefixed_id_gets_the_request_prefix() {
    let mut message = message_with_id("abc");
    ensure_request_id(&mut message);
    assert_eq!(message.id, "req-abc");
}

#[test]
fn request_and_response_prefixes_are_kept() {
    for id in ["req-1", "res-1"] {
        let mut message = message_with_id(id);
        ensure_request_id(&mut message);
        assert_eq!(message.id, id);
    }
}

fn target() -> ActorId {
    ActorId::new("target", "worker", "ns", "node1").unwrap()
}

#[test]
fn registry_timeout_maps_to_ref_timeout() {
    let mapped = ActorRegistryError::Timeout.into_ref_error(&target());
    assert!(matches!(mapped, ActorRefError::Timeout));
}

#[test]
fn registry_not_found_keeps_a_parsable_actor_id() {
    let id = target();
    let mapped = ActorRegistryError::ActorNotFound(id.to_string()).into_ref_error(&target());
    assert!(matches!(mapped, ActorRefError::ActorNotFound(found) if found == id));
}

#[test]
fn registry_not_found_with_unparsable_id_still_names_an_actor() {
    let mapped = ActorRegistryError::ActorNotFound("???".to_string()).into_ref_error(&target());
    assert!(matches!(mapped, ActorRefError::ActorNotFound(_)));
}

#[test]
fn other_registry_errors_become_send_failures() {
    let mapped = ActorRegistryError::SendFailed("boom".to_string()).into_ref_error(&target());
    assert!(matches!(mapped, ActorRefError::SendFailed(m) if m.contains("boom")));
}

#[test]
fn a_full_mailbox_and_a_visibility_denial_keep_their_kind() {
    let full = ActorRegistryError::MailboxFull {
        depth: 3,
        capacity: 4,
        retry_after_ms: 9,
    }
    .into_ref_error(&target());
    assert!(matches!(
        full,
        ActorRefError::MailboxFull {
            depth: 3,
            capacity: 4,
            retry_after_ms: 9
        }
    ));
    let denied = ActorRegistryError::VisibilityDenied("no".to_string()).into_ref_error(&target());
    assert!(matches!(denied, ActorRefError::VisibilityDenied(m) if m == "no"));
    let namespace = ActorRegistryError::NamespaceNotAllowed.into_ref_error(&target());
    assert!(matches!(namespace, ActorRefError::NamespaceNotAllowed));
}
