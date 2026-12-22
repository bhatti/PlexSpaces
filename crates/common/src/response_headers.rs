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

//! The defence-in-depth headers of every response that carries content the node does not
//! trust (tenant pages, blob downloads) or must not be framed (dashboard pages).
//!
//! Decision: one helper in `plexspaces-common`, the crate the three serving crates (node, blob,
//! dashboard) already share; the values are `from_static`, so no header can fail to parse.
//! Rejected: a copy per crate (the lists drift).

use http::header::{
    HeaderMap, HeaderValue, CONTENT_SECURITY_POLICY, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS,
};

/// Downloads of stored bytes (blobs): opaque origin, so a stored HTML or SVG file cannot act
/// with the node's cookies when opened.
pub const DOWNLOAD_POLICY: &str = "sandbox";

/// Pages a tenant deploys under `/apps/`: scripts run, in an opaque origin, and cannot be framed.
pub const TENANT_PAGE_POLICY: &str = "sandbox allow-scripts; frame-ancestors 'none'";

/// The node's own dashboard pages: no framing, base-URI change or plugin content. The script
/// source policy is a separate step, since the pages carry inline scripts.
pub const DASHBOARD_PAGE_POLICY: &str =
    "frame-ancestors 'none'; base-uri 'none'; object-src 'none'";

/// Sets `nosniff` and `Referrer-Policy: no-referrer` (replacing earlier values) and the
/// `Content-Security-Policy` `policy` (one of this module's constants) unless the response
/// already has one.
///
/// Decision: a policy a handler set stays, so a route-wide layer cannot weaken the stricter
/// policy of one route (the blob download's `sandbox`). Rejected: exempting routes in each layer.
pub fn insert_hardening_headers(headers: &mut HeaderMap, policy: &'static str) {
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers
        .entry(CONTENT_SECURITY_POLICY)
        .or_insert(HeaderValue::from_static(policy));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_policy_is_set_with_nosniff_and_no_referrer() {
        for policy in [DOWNLOAD_POLICY, TENANT_PAGE_POLICY, DASHBOARD_PAGE_POLICY] {
            let mut headers = HeaderMap::new();
            headers.insert(REFERRER_POLICY, HeaderValue::from_static("origin"));
            insert_hardening_headers(&mut headers, policy);
            assert_eq!(headers[X_CONTENT_TYPE_OPTIONS], "nosniff");
            assert_eq!(headers[REFERRER_POLICY], "no-referrer");
            assert_eq!(headers[CONTENT_SECURITY_POLICY], policy);
            assert_eq!(headers.get_all(CONTENT_SECURITY_POLICY).iter().count(), 1);
        }
    }

    #[test]
    fn a_policy_the_handler_set_is_not_replaced() {
        let mut headers = HeaderMap::new();
        headers.insert(
            CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(DOWNLOAD_POLICY),
        );
        insert_hardening_headers(&mut headers, DASHBOARD_PAGE_POLICY);
        assert_eq!(headers[CONTENT_SECURITY_POLICY], DOWNLOAD_POLICY);
        assert_eq!(headers.get_all(CONTENT_SECURITY_POLICY).iter().count(), 1);
    }

    #[test]
    fn a_tenant_page_cannot_be_framed_and_a_download_is_sandboxed() {
        assert!(TENANT_PAGE_POLICY.contains("frame-ancestors 'none'"));
        assert!(TENANT_PAGE_POLICY.starts_with("sandbox"));
        assert_eq!(DOWNLOAD_POLICY, "sandbox");
    }
}
