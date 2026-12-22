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

//! Request-context construction shared by the gRPC and HTTP blob servers.
//!
//! ## Security
//! Both servers receive the caller's identity as `x-tenant-id` / `x-user-id` / `x-admin` and
//! `x-allowed-namespaces` headers and must only ever be reachable through an authentication layer
//! that **removes any client-supplied copy of those headers, sets them from verified credentials
//! and inserts the [`AuthLayerApplied`] marker**: the node's gRPC auth layer and the blob HTTP
//! middleware. This module turns those headers into a [`RequestContext`] and authorizes the
//! request's namespace against the caller's grant with the shared rule
//! (`RequestContextExt::authorize_namespace`):
//! - a request WITHOUT the marker skipped the layer and is `Unauthenticated`, whatever headers it
//!   carries (fail closed; there is no constructor flag that could be wired wrongly);
//! - a missing or empty tenant is `Unauthenticated`, so a request never runs against a blank
//!   tenant;
//! - `x-namespace` is not part of the credentials and is taken from the request. An absent or
//!   empty namespace is the empty namespace, a scope of its own for blobs: only a wildcard grant
//!   or an admin may name it, a restricted caller gets `PermissionDenied`. A namespace outside
//!   the grant, or a header that is not text, is `PermissionDenied` too;
//! - with authentication off (the marker says so) the context is unrestricted.
//!
//! Decision: blob reads the marker and the grant itself from the request instead of taking an
//! `auth_enabled` flag at construction, so one rule decides for gRPC and REST and the answer is
//! what the layer did for this request. Rejected alternatives: a constructor flag per server
//! (each copy could be wired wrongly) and depending on the actor crate for its request-context
//! helpers (the blob crate sits below it; the marker and the header constant therefore live in
//! `plexspaces_common`).

use crate::{BlobError, BlobResult};
use axum::http::{Extensions, HeaderMap};
use plexspaces_common::{
    parse_allowed_namespaces_header, AuthLayerApplied, RequestContext, RequestContextError,
    RequestContextExt, ADMIN_HEADER, ALLOWED_NAMESPACES_HEADER, NAMESPACE_HEADER, TENANT_HEADER,
    USER_ID_HEADER,
};

/// The refusal of a namespace the caller's grant does not cover.
fn denied() -> BlobError {
    BlobError::PermissionDenied(RequestContextError::NamespaceNotAllowed.to_string())
}

/// The grant of the trusted `x-allowed-namespaces` header: absent, empty or non-text is an empty
/// grant (reaches nothing); a second value means something upstream is forging and is refused.
fn allowed_namespaces(headers: &HeaderMap) -> BlobResult<Vec<String>> {
    let mut values = headers.get_all(ALLOWED_NAMESPACES_HEADER).iter();
    let Some(first) = values.next() else {
        return Ok(Vec::new());
    };
    if values.next().is_some() {
        return Err(denied());
    }
    Ok(first
        .to_str()
        .map(parse_allowed_namespaces_header)
        .unwrap_or_default())
}

/// Build the [`RequestContext`] of a request from its (already authenticated) headers and the
/// auth layer's marker in `extensions`, authorized for the request's namespace.
///
/// # Errors
/// - [`BlobError::Unauthenticated`] when the request carries no [`AuthLayerApplied`] marker or
///   the tenant is absent or empty.
/// - [`BlobError::PermissionDenied`] when the namespace is not covered by the caller's grant.
pub fn authorized_blob_context(
    headers: &HeaderMap,
    extensions: &Extensions,
) -> BlobResult<RequestContext> {
    let auth_enabled = AuthLayerApplied::of(extensions)
        .ok_or_else(|| BlobError::Unauthenticated("request was not authenticated".to_string()))?
        .auth_enabled();
    let text = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.is_empty())
    };
    let tenant = text(TENANT_HEADER).ok_or_else(|| {
        BlobError::Unauthenticated(format!(
            "missing or empty {TENANT_HEADER}; authentication required"
        ))
    })?;
    let namespace = match headers.get(NAMESPACE_HEADER) {
        Some(value) => value.to_str().map_err(|_| denied())?,
        None => "",
    };
    // Without authentication nothing vouches for the admin flag or the grant, so neither is read
    // (and the context is unrestricted anyway).
    let admin = auth_enabled && matches!(text(ADMIN_HEADER), Some("true" | "1"));
    let allowed_namespaces = if auth_enabled {
        allowed_namespaces(headers)?
    } else {
        Vec::new()
    };
    let skeleton = RequestContext {
        tenant_id: tenant.to_string(),
        namespace: namespace.to_string(),
        user_id: text(USER_ID_HEADER).unwrap_or_default().to_string(),
        admin,
        allowed_namespaces,
        ..Default::default()
    };
    let ctx = RequestContext::from_auth(skeleton, auth_enabled, None).map_err(|e| match e {
        RequestContextError::NamespaceNotAllowed => denied(),
        other => BlobError::Unauthenticated(other.to_string()),
    })?;
    // `from_auth` checks a named namespace; the empty one is a scope of its own for blobs.
    ctx.authorize_namespace(ctx.namespace())
        .map_err(|_| denied())?;
    Ok(ctx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(*name, HeaderValue::from_str(value).unwrap());
        }
        map
    }

    fn marked(auth_enabled: bool) -> Extensions {
        let mut extensions = Extensions::new();
        extensions.insert(AuthLayerApplied::new(auth_enabled));
        extensions
    }

    fn build(pairs: &[(&'static str, &str)], auth_enabled: bool) -> BlobResult<RequestContext> {
        authorized_blob_context(&headers(pairs), &marked(auth_enabled))
    }

    fn is_denied(result: BlobResult<RequestContext>) -> bool {
        matches!(result, Err(BlobError::PermissionDenied(_)))
    }

    #[test]
    fn empty_or_missing_tenant_is_rejected() {
        for tenant in [None, Some("")] {
            let mut pairs = vec![("x-namespace", "ns")];
            if let Some(tenant) = tenant {
                pairs.push(("x-tenant-id", tenant));
            }
            for auth_enabled in [true, false] {
                let err = build(&pairs, auth_enabled).unwrap_err();
                assert!(matches!(err, BlobError::Unauthenticated(_)));
            }
        }
    }

    #[test]
    fn a_request_without_the_marker_is_unauthenticated_whatever_it_sends() {
        let sent = headers(&[
            ("x-tenant-id", "t"),
            ("x-namespace", "ns"),
            ("x-admin", "true"),
            ("x-allowed-namespaces", "*"),
        ]);
        let err = authorized_blob_context(&sent, &Extensions::new()).unwrap_err();
        assert!(matches!(err, BlobError::Unauthenticated(_)));
    }

    #[test]
    fn authentication_off_is_unrestricted_and_the_empty_namespace_is_its_own_scope() {
        let ctx = build(&[("x-tenant-id", "t"), ("x-user-id", "u")], false).unwrap();
        assert_eq!(
            (ctx.tenant_id(), ctx.namespace(), ctx.user_id()),
            ("t", "", Some("u"))
        );
        let named = build(&[("x-tenant-id", "t"), ("x-namespace", "any")], false).unwrap();
        assert_eq!(named.namespace(), "any");
    }

    #[test]
    fn a_restricted_grant_reaches_only_its_own_namespaces() {
        let grant = ("x-allowed-namespaces", "a,b");
        let own = build(&[("x-tenant-id", "t"), ("x-namespace", "a"), grant], true).unwrap();
        assert_eq!(own.namespace(), "a");
        assert!(is_denied(build(
            &[("x-tenant-id", "t"), ("x-namespace", "c"), grant],
            true
        )));
        // No namespace named is the empty namespace, which a restricted grant does not cover.
        assert!(is_denied(build(&[("x-tenant-id", "t"), grant], true)));
    }

    #[test]
    fn a_wildcard_or_an_admin_reaches_every_namespace_including_the_empty_one() {
        let wildcard = ("x-allowed-namespaces", "*");
        for ns in ["", "anything"] {
            let ctx = build(&[("x-tenant-id", "t"), ("x-namespace", ns), wildcard], true).unwrap();
            assert_eq!(ctx.namespace(), ns);
        }
        let admin = [
            ("x-tenant-id", "t"),
            ("x-admin", "true"),
            ("x-namespace", "x"),
        ];
        assert!(build(&admin, true).is_ok());
        // With authentication off the context is unrestricted anyway.
        assert!(build(&admin, false).is_ok());
    }

    #[test]
    fn no_grant_a_forged_second_grant_and_a_non_text_namespace_are_refused() {
        assert!(is_denied(build(
            &[("x-tenant-id", "t"), ("x-namespace", "a")],
            true
        )));
        let twice = [
            ("x-tenant-id", "t"),
            ("x-namespace", "a"),
            ("x-allowed-namespaces", "a"),
            ("x-allowed-namespaces", "*"),
        ];
        assert!(is_denied(build(&twice, true)));
        let mut sent = headers(&[("x-tenant-id", "t"), ("x-allowed-namespaces", "*")]);
        sent.insert(
            NAMESPACE_HEADER,
            HeaderValue::from_bytes(&[0xff, 0xfe]).unwrap(),
        );
        assert!(is_denied(authorized_blob_context(&sent, &marked(true))));
    }
}
