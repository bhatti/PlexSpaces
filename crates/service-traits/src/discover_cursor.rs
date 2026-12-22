// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Keyset position of an object-registry discovery sweep.
//!
//! # Purpose
//! Offset paging skips or repeats entries when the rows before the offset change between
//! pages (a health update moves an entry out of a health-filtered result). A cursor names the
//! last key read instead, so every page starts strictly after it however the rows around it
//! change.
//!
//! # Architecture Context
//! The key is the registry's primary key `(tenant_id, namespace, object_type, object_id)`.
//! SQL backends compare it as a row value, DynamoDB maps it to `ExclusiveStartKey`. The
//! cursor travels over gRPC as the opaque `page_token` / `next_page_token` strings.
//!
//! # Security
//! The token codec, scope check and unsigned-marker model are shared with every other keyset
//! list ([`plexspaces_common::paging`]); only the key shape lives here. Every query is filtered
//! by the caller's own tenant and namespace in the repository, and [`DiscoverCursor::check_scope`]
//! rejects a token that names another tenant or namespace, so the worst a forged token does is
//! start a caller's own sweep at a different position.
//!
//! # Ordering
//! The order of a cursor page is the backend's stable key order, and a token is only valid
//! for the filter and scope that produced it. The gRPC `Discover` call accepts no other order:
//! it rejects `sort_by` and `descending` rather than ignore them.
//!
//! - SQL backends (SQLite, PostgreSQL): the primary key `(tenant, namespace, type, id)`,
//!   ascending, across every scope the caller can see.
//! - DynamoDB: the order of the index or table read that serves the filter. One tenant and
//!   namespace reads the type index (object type and id, ascending); a filter naming a node
//!   reads the node index (tenant and namespace, then table key); any other wide scope scans
//!   the table, whose order is stable but is not the primary key order (it follows the hash of
//!   the partition key). Cross-tenant scans of the system scope therefore page completely and
//!   without repeats, but not sorted by tenant.
//!
//! # Examples
//! ```rust
//! use plexspaces_service_traits::{DiscoverCursor, ObjectRegistration};
//!
//! let last = ObjectRegistration {
//!     tenant_id: "t".into(),
//!     namespace: "ns".into(),
//!     object_type: 1,
//!     object_id: "a1".into(),
//!     ..Default::default()
//! };
//! let token = DiscoverCursor::after(&last).to_token();
//! assert_eq!(DiscoverCursor::from_token(&token).unwrap(), DiscoverCursor::after(&last));
//! ```

use crate::object_registry::ObjectRegistration;
use plexspaces_common::paging::{self, PageTokenError};
use plexspaces_common::RequestContext;

/// Longest value, in bytes, of a tenant, namespace or object id: the shared
/// [`plexspaces_common::paging::MAX_KEY_FIELD_LEN`], re-exported so the registry's callers keep
/// one path. Registration enforces it, so [`MAX_TOKEN_LEN`] holds for every key the registry
/// stores.
pub use plexspaces_common::paging::MAX_KEY_FIELD_LEN;

/// Longest decimal rendering of an `i32` object type ("-2147483648").
const MAX_TYPE_DIGITS: usize = 11;

/// Longest token [`DiscoverCursor::to_token`] can produce: the shared codec's prefix plus the
/// hex of the type digits, three NUL separators and three maximal key fields. This is the
/// `max_len` of `page_token` and `next_page_token` in `object_registry.proto`.
pub const MAX_TOKEN_LEN: usize = paging::max_token_len(MAX_TYPE_DIGITS + 3 + 3 * MAX_KEY_FIELD_LEN);

/// Primary key of one registration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectKey {
    /// Tenant the object is registered in.
    pub tenant_id: String,
    /// Namespace the object is registered in.
    pub namespace: String,
    /// `ObjectType` of the object as its proto number.
    pub object_type: i32,
    /// Object id, unique per tenant, namespace and type.
    pub object_id: String,
}

impl From<&ObjectRegistration> for ObjectKey {
    fn from(registration: &ObjectRegistration) -> Self {
        Self {
            tenant_id: registration.tenant_id.clone(),
            namespace: registration.namespace.clone(),
            object_type: registration.object_type,
            object_id: registration.object_id.clone(),
        }
    }
}

impl ObjectKey {
    /// Encoding handed to the shared token codec. Decision: object type first as its decimal
    /// number, then the scope, then the id, which is last so it may contain any character; the
    /// other fields never contain NUL.
    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        paging::join_key_fields(&[
            &self.object_type.to_string(),
            &self.tenant_id,
            &self.namespace,
            &self.object_id,
        ])
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self, PageTokenError> {
        let fields = paging::split_key_fields(bytes, 4)?;
        Ok(Self {
            object_type: fields[0].parse().map_err(|_| PageTokenError::Malformed)?,
            tenant_id: fields[1].to_string(),
            namespace: fields[2].to_string(),
            object_id: fields[3].to_string(),
        })
    }
}

/// Position of a keyset-paged discover: the start of the key order, or strictly after a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoverCursor {
    /// The first page.
    First,
    /// Every entry whose key sorts after this one.
    After(ObjectKey),
}

impl DiscoverCursor {
    /// The cursor that continues after `last`, the final entry of the previous page.
    pub fn after(last: &ObjectRegistration) -> Self {
        Self::After(ObjectKey::from(last))
    }

    /// The key to continue after, `None` for the first page.
    pub fn key(&self) -> Option<&ObjectKey> {
        match self {
            Self::First => None,
            Self::After(key) => Some(key),
        }
    }

    /// Opaque token for this cursor; empty for [`Self::First`], so the first request and an
    /// absent token mean the same.
    pub fn to_token(&self) -> String {
        self.key()
            .map_or_else(String::new, |key| paging::encode_token(&key.to_bytes()))
    }

    /// Parses a token produced by [`Self::to_token`]; the empty token is [`Self::First`].
    pub fn from_token(token: &str) -> Result<Self, PageTokenError> {
        match paging::decode_token(token, MAX_TOKEN_LEN)? {
            None => Ok(Self::First),
            Some(bytes) => ObjectKey::from_bytes(&bytes).map(Self::After),
        }
    }

    /// Fails closed unless the cursor lies inside the scope of `ctx`
    /// ([`paging::check_scope`] on the key's tenant and namespace).
    pub fn check_scope(&self, ctx: &RequestContext) -> Result<(), PageTokenError> {
        match self.key() {
            None => Ok(()),
            Some(key) => paging::check_scope(ctx, &key.tenant_id, &key.namespace),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_common::RequestContextExt;

    fn key() -> ObjectKey {
        ObjectKey {
            tenant_id: "tenant-a".into(),
            namespace: "ns".into(),
            object_type: 1,
            object_id: "id with \0 and \u{e9}".into(),
        }
    }

    #[test]
    fn token_round_trips_any_object_id() {
        let cursor = DiscoverCursor::After(key());
        assert_eq!(
            DiscoverCursor::from_token(&cursor.to_token()).unwrap(),
            cursor
        );
    }

    #[test]
    fn longest_key_fits_the_token_bound_exactly() {
        let cursor = DiscoverCursor::After(ObjectKey {
            tenant_id: "t".repeat(MAX_KEY_FIELD_LEN),
            namespace: "n".repeat(MAX_KEY_FIELD_LEN),
            object_type: i32::MIN,
            object_id: "\u{0}".repeat(MAX_KEY_FIELD_LEN),
        });
        let token = cursor.to_token();
        assert_eq!(token.len(), MAX_TOKEN_LEN);
        assert_eq!(DiscoverCursor::from_token(&token).unwrap(), cursor);
    }

    #[test]
    fn empty_token_is_the_first_page() {
        assert_eq!(DiscoverCursor::First.to_token(), "");
        assert_eq!(
            DiscoverCursor::from_token("").unwrap(),
            DiscoverCursor::First
        );
    }

    #[test]
    fn malformed_tokens_are_rejected() {
        let valid = DiscoverCursor::After(key()).to_token();
        let truncated = &valid[..valid.len() - 1];
        for token in ["garbage", "v2.00"] {
            assert_eq!(
                DiscoverCursor::from_token(token),
                Err(PageTokenError::UnknownVersion),
                "{token}"
            );
        }
        for token in ["v1.zz", "v1.0", truncated, "v1.ff", "v1.3100"] {
            assert_eq!(
                DiscoverCursor::from_token(token),
                Err(PageTokenError::Malformed),
                "{token}"
            );
        }
        let oversized = format!("v1.{}", "0".repeat(MAX_TOKEN_LEN));
        assert_eq!(
            DiscoverCursor::from_token(&oversized),
            Err(PageTokenError::TooLong)
        );
    }

    #[test]
    fn non_numeric_type_is_rejected() {
        let hex: String = "x\0t\0n\0id".bytes().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            DiscoverCursor::from_token(&format!("v1.{hex}")),
            Err(PageTokenError::Malformed)
        );
    }

    #[test]
    fn scope_check_confines_cursor_to_the_callers_tenant_and_namespace() {
        let cursor = DiscoverCursor::After(key());
        let own = RequestContext::new_without_auth("tenant-a".into(), "ns".into());
        let other_tenant = RequestContext::new_without_auth("tenant-b".into(), "ns".into());
        let other_ns = RequestContext::new_without_auth("tenant-a".into(), "other".into());
        let any_ns = RequestContext::new_without_auth("tenant-a".into(), String::new());
        assert!(cursor.check_scope(&own).is_ok());
        assert!(cursor.check_scope(&any_ns).is_ok());
        assert_eq!(
            cursor.check_scope(&other_tenant),
            Err(PageTokenError::WrongTenant)
        );
        assert_eq!(
            cursor.check_scope(&other_ns),
            Err(PageTokenError::WrongNamespace)
        );
        assert!(cursor.check_scope(&RequestContext::system_admin()).is_ok());
        assert!(DiscoverCursor::First.check_scope(&other_tenant).is_ok());
    }
}
