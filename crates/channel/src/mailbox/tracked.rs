// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Which messages take part in idempotent delivery.

use crate::mailbox::ordering::overwrite_key;
use plexspaces_proto::common::v1::Message as ProtoMessage;

/// The idempotency key the node store tracks for `message`, if any.
///
/// A keyed message is tracked unless it is a last-write-wins message: for those the key names the
/// slot being replaced, not a delivery to deduplicate.
pub(crate) fn tracked_key(message: &ProtoMessage) -> Option<&str> {
    Some(message.idempotency_key.as_str())
        .filter(|key| !key.is_empty() && overwrite_key(message).is_none())
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_proto::v1::common::ConflictResolutionPolicy;

    fn message(key: &str, policy: ConflictResolutionPolicy) -> ProtoMessage {
        ProtoMessage {
            idempotency_key: key.into(),
            conflict_resolution: policy as i32,
            ..Default::default()
        }
    }

    #[test]
    fn keyed_messages_are_tracked_unless_they_overwrite() {
        use ConflictResolutionPolicy::{
            ConflictResolutionPolicyKeepOriginal as Keep,
            ConflictResolutionPolicyOverwrite as Overwrite,
        };
        assert_eq!(tracked_key(&message("k", Keep)), Some("k"));
        assert_eq!(tracked_key(&message("", Keep)), None);
        assert_eq!(tracked_key(&message("k", Overwrite)), None);
    }
}
