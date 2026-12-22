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

//! Declaration of an HTTP route: the one definition every crate that registers routes lists its
//! routes with, so the node's gateway and the guard tests read the same facts.
//!
//! A crate that registers HTTP routes declares them as a table of [`RouteDecl`]. The gateway
//! (`plexspaces-node`) reads the `Public` rows to decide which routes skip authentication, and
//! the guard tests compare each table with the router that is really registered.
//!
//! ## Decisions (docs/security.md, "Route tables")
//! - One table per registering crate, next to the code that registers the routes. Rejected
//!   alternative: one central list in the gateway, which every crate would have to be edited
//!   into and which cannot see a route a crate registers later.
//! - A route that is not `Public` requires a token, so a new route is protected until it is
//!   declared public with a reason.
//! - No route scope field or admin access level: nothing would check their meaning.

use http::Method;

/// Who may call a route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteAccess {
    /// No credentials are required; `reason` says why and is logged when the gateway starts.
    Public {
        /// Why the route is public.
        reason: &'static str,
    },
    /// Any verified token.
    Authenticated,
}

impl RouteAccess {
    /// Whether a request needs a verified token.
    pub const fn requires_token(&self) -> bool {
        !matches!(self, RouteAccess::Public { .. })
    }
}

/// One HTTP route as registered with the router.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteDecl {
    /// The method the route answers; a `HEAD` is the `GET` of the same route.
    pub method: Method,
    /// The pattern as registered with the router (`MatchedPath`), e.g. `/dashboard/node/{node_id}`.
    pub path: &'static str,
    /// Who may call it.
    pub access: RouteAccess,
    /// The name of the handler function.
    pub handler: &'static str,
    /// The source file that registers the route, relative to `crates/`.
    pub source: &'static str,
}

impl RouteDecl {
    /// Whether a request needs a verified token.
    pub const fn requires_token(&self) -> bool {
        self.access.requires_token()
    }

    /// Whether `method` on `pattern` is this route and the route is public.
    pub fn is_public_for(&self, method: &Method, pattern: &str) -> bool {
        !self.requires_token() && self.path == pattern && self.answers(method)
    }

    /// Whether the route answers `method`; a `HEAD` request is the `GET` of the same route.
    pub fn answers(&self, method: &Method) -> bool {
        self.method == *method || (self.method == Method::GET && *method == Method::HEAD)
    }
}

/// Panics when two rows of `routes` have the same method and path. Distinct methods on one
/// path are allowed.
pub fn assert_unique(routes: &[RouteDecl]) {
    for (index, route) in routes.iter().enumerate() {
        let repeated = routes[index + 1..]
            .iter()
            .any(|other| other.method == route.method && other.path == route.path);
        assert!(
            !repeated,
            "route {} {} is declared twice",
            route.method, route.path
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn row(method: Method, path: &'static str, access: RouteAccess) -> RouteDecl {
        RouteDecl {
            method,
            path,
            access,
            handler: "h",
            source: "common/src/http_route.rs",
        }
    }

    #[test]
    fn only_a_public_route_skips_the_token() {
        let public = RouteAccess::Public {
            reason: "static page",
        };
        assert!(!public.requires_token());
        assert!(RouteAccess::Authenticated.requires_token());
    }

    #[test]
    fn a_public_route_is_public_for_its_method_and_head_only() {
        let page = row(Method::GET, "/page", RouteAccess::Public { reason: "page" });
        assert!(page.is_public_for(&Method::GET, "/page"));
        assert!(page.is_public_for(&Method::HEAD, "/page"));
        assert!(!page.is_public_for(&Method::POST, "/page"));
        assert!(!page.is_public_for(&Method::GET, "/other"));
        let logout = row(
            Method::POST,
            "/out",
            RouteAccess::Public { reason: "logout" },
        );
        assert!(logout.is_public_for(&Method::POST, "/out"));
        assert!(!logout.is_public_for(&Method::HEAD, "/out"));
    }

    #[test]
    fn an_authenticated_route_is_never_public() {
        let data = row(Method::GET, "/api/data", RouteAccess::Authenticated);
        assert!(!data.is_public_for(&Method::GET, "/api/data"));
        assert!(data.requires_token());
    }

    #[test]
    fn distinct_methods_on_one_path_are_unique() {
        assert_unique(&[
            row(Method::GET, "/a", RouteAccess::Authenticated),
            row(Method::POST, "/a", RouteAccess::Authenticated),
        ]);
    }

    #[test]
    #[should_panic(expected = "GET /a is declared twice")]
    fn the_same_method_and_path_twice_is_refused() {
        assert_unique(&[
            row(Method::GET, "/a", RouteAccess::Authenticated),
            row(Method::GET, "/a", RouteAccess::Public { reason: "page" }),
        ]);
    }
}
