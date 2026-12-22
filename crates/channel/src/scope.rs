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

//! Tenant and namespace scope of a channel, and the backend names derived from it.
//!
//! A channel belongs to exactly one `(tenant_id, namespace)`. Every backend resource it
//! touches (Redis stream key, Kafka topic, NATS subject, SQS queue, UDP envelope, SQL rows)
//! is named from the scope plus the channel name, so a tenant, namespace or channel name can
//! never collide with, or address, another scope.
//!
//! ## Design
//! Each backend has its own legal alphabet and separator, so there is one derivation per
//! alphabet. All of them percent-style encode every byte outside the alphabet *and* the
//! escape character itself, and join the three segments with a separator that never survives
//! encoding. That makes each derivation injective: two distinct `(tenant, namespace, name)`
//! triples always produce distinct names.

use crate::{ChannelError, ChannelResult};
use plexspaces_common::{key_segment, RequestContext, RequestContextExt};

/// Tenant and namespace a channel is created for.
///
/// Built from the caller's [`RequestContext`] (never from `RequestContext::internal()`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ChannelScope {
    tenant_id: String,
    namespace: String,
}

impl ChannelScope {
    /// Creates a scope from explicit tenant and namespace identifiers.
    ///
    /// Infallible so literals (`"system"`, test fixtures) stay simple; every backend constructor
    /// calls [`ChannelScope::validate`], so a scope with an empty tenant can never own a channel.
    pub fn new(tenant_id: impl Into<String>, namespace: impl Into<String>) -> Self {
        Self {
            tenant_id: tenant_id.into(),
            namespace: namespace.into(),
        }
    }

    /// Creates the scope of `ctx`.
    ///
    /// ## Errors
    /// - [`ChannelError::InvalidConfiguration`]: the context carries an empty tenant (see
    ///   [`ChannelScope::validate`])
    pub fn from_context(ctx: &RequestContext) -> ChannelResult<Self> {
        let scope = Self::new(ctx.tenant_id(), ctx.namespace());
        scope.validate()?;
        Ok(scope)
    }

    /// Checks that the scope can own a channel.
    ///
    /// An empty tenant is rejected: it would silently share one key space with every other
    /// caller that forgot to set a tenant, which defeats tenant isolation. (An empty namespace
    /// is allowed; it is a distinct, injectively encoded segment.)
    ///
    /// ## Errors
    /// - [`ChannelError::InvalidConfiguration`]: the tenant is empty
    pub fn validate(&self) -> ChannelResult<()> {
        if self.tenant_id.is_empty() {
            return Err(ChannelError::InvalidConfiguration(
                "channel scope requires a non-empty tenant_id".to_string(),
            ));
        }
        Ok(())
    }

    /// Tenant identifier.
    pub fn tenant_id(&self) -> &str {
        &self.tenant_id
    }

    /// Namespace identifier.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Key for stores that accept arbitrary key text without a separator restriction
    /// (Redis keys, UDP envelope scope): `tenant:namespace:name`, each segment percent-encoded
    /// with [`key_segment`] so `:` never occurs inside a segment.
    pub fn key(&self, name: &str) -> String {
        format!(
            "{}:{}:{}",
            key_segment(&self.tenant_id),
            key_segment(&self.namespace),
            key_segment(name)
        )
    }

    /// NATS subject: `tenant.namespace.name`. Subject tokens must not contain `.`, `*`, `>` or
    /// whitespace, so those bytes are percent-encoded along with everything `key_segment` encodes.
    pub fn subject(&self, name: &str) -> String {
        let token = |v: &str| key_segment(v).replace('.', "%2E");
        format!(
            "{}.{}.{}",
            token(&self.tenant_id),
            token(&self.namespace),
            token(name)
        )
    }

    /// Name for systems that only allow `[A-Za-z0-9_.-]` (Kafka topics): `tenant.namespace.name`.
    ///
    /// `_` is the escape character (`_XX` hex), so `.` joins segments unambiguously and every
    /// other byte (including `_` itself) is escaped.
    pub fn restricted_name(&self, name: &str) -> String {
        format!(
            "{}.{}.{}",
            escape_with(&self.tenant_id, '_', b"-"),
            escape_with(&self.namespace, '_', b"-"),
            escape_with(name, '_', b"-")
        )
    }

    /// Name for systems that only allow `[A-Za-z0-9_-]` (SQS queues): `tenant-namespace-name`
    /// with `-` as separator and `_` as escape character (`_XX` hex); `-` inside a segment is
    /// escaped too, so the separator is unambiguous.
    pub fn queue_name(&self, name: &str) -> String {
        format!(
            "{}-{}-{}",
            escape_with(&self.tenant_id, '_', b""),
            escape_with(&self.namespace, '_', b""),
            escape_with(name, '_', b"")
        )
    }
}

/// Keeps ASCII alphanumerics and the bytes in `extra_keep`; escapes every other byte (and
/// `escape` itself) as `escape` followed by two uppercase hex digits.
fn escape_with(value: &str, escape: char, extra_keep: &[u8]) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        let keep = (b.is_ascii_alphanumeric() || extra_keep.contains(&b)) && b as char != escape;
        if keep {
            out.push(b as char);
        } else {
            out.push(escape);
            out.push_str(&format!("{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    const SAMPLES: [&str; 9] = ["", "a", "a.b", "a:b", "a-b", "a_b", "a b", "a*>", "a%2Eb"];

    fn assert_injective(derive: impl Fn(&ChannelScope, &str) -> String) {
        let mut seen = HashSet::new();
        for t in SAMPLES {
            for ns in SAMPLES {
                for n in SAMPLES {
                    let name = derive(&ChannelScope::new(t, ns), n);
                    assert!(
                        seen.insert(name.clone()),
                        "collision on {name} for ({t:?},{ns:?},{n:?})"
                    );
                }
            }
        }
    }

    #[test]
    fn key_is_injective_and_colon_free_per_segment() {
        assert_injective(|s, n| s.key(n));
        assert_eq!(ChannelScope::new("t:1", "ns").key("q"), "t%3A1:ns:q");
    }

    #[test]
    fn subject_is_injective_and_has_exactly_three_tokens() {
        assert_injective(|s, n| s.subject(n));
        let subject = ChannelScope::new("a.b", "c*d").subject("e>f g");
        assert_eq!(subject.split('.').count(), 3, "{subject}");
        assert!(!subject.contains(['*', '>', ' ']));
    }

    #[test]
    fn restricted_name_is_injective_and_uses_only_legal_bytes() {
        assert_injective(|s, n| s.restricted_name(n));
        let name = ChannelScope::new("t/1", "ns:2").restricted_name("q.é");
        assert!(name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')));
        assert_eq!(name.split('.').count(), 3, "{name}");
    }

    #[test]
    fn queue_name_is_injective_and_uses_only_legal_bytes() {
        assert_injective(|s, n| s.queue_name(n));
        let name = ChannelScope::new("t.1", "ns:2").queue_name("q-é");
        assert!(name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')));
    }

    #[test]
    fn different_tenants_never_share_a_name() {
        let a = ChannelScope::new("tenant-a", "ns");
        let b = ChannelScope::new("tenant-b", "ns");
        assert_ne!(a.key("q"), b.key("q"));
        assert_ne!(a.subject("q"), b.subject("q"));
        assert_ne!(a.restricted_name("q"), b.restricted_name("q"));
        assert_ne!(a.queue_name("q"), b.queue_name("q"));
    }

    #[test]
    fn from_context_copies_tenant_and_namespace() {
        let ctx = RequestContext::new_without_auth("t".to_string(), "n".to_string());
        let scope = ChannelScope::from_context(&ctx).unwrap();
        assert_eq!((scope.tenant_id(), scope.namespace()), ("t", "n"));
    }

    #[test]
    fn an_empty_tenant_is_rejected_with_a_typed_error() {
        let ctx = RequestContext::new_without_auth(String::new(), "n".to_string());
        assert!(matches!(
            ChannelScope::from_context(&ctx),
            Err(ChannelError::InvalidConfiguration(m)) if m.contains("tenant_id")
        ));
        assert!(matches!(
            ChannelScope::new("", "n").validate(),
            Err(ChannelError::InvalidConfiguration(m))
                if m == "channel scope requires a non-empty tenant_id"
        ));
        assert!(ChannelScope::new("t", "").validate().is_ok());
    }
}
