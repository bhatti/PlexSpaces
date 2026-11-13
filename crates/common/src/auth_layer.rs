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

//! The request extension that proves a request passed the node's authentication layer.

/// Marker that a request passed the node's authentication layer, and whether that layer
/// authenticates.
///
/// # Purpose
/// A service trusts the identity and grant headers of a request only if the layer that stamps
/// them ran. That layer inserts this marker on every request it processes (authenticated,
/// node-call and authentication-off alike) after removing any marker on the arriving request.
///
/// # Architecture Context
/// Defined in the lowest crate that carries the request context, because the blob servers do not
/// depend on the actor crate; the actor crate re-exports it. A request WITHOUT the marker skipped
/// the layer (an in-process caller) and is not authenticated: the readers fail closed.
///
/// Production inserters: `node::grpc_auth` (gRPC layer), `node::blob_http_router::authenticate`,
/// `node::http_gateway::scoped_grpc_request` and the dashboard's gRPC bridge.
///
/// Decision: one marker per request, and [`AuthLayerApplied::new`] stays `pub` (other crates
/// stamp it in tests); the alternatives are in docs/security.md, "Auth layer marker".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuthLayerApplied {
    auth_enabled: bool,
}

impl AuthLayerApplied {
    /// The marker of a layer that authenticates (`true`) or is switched off (`false`).
    pub fn new(auth_enabled: bool) -> Self {
        Self { auth_enabled }
    }

    /// Whether the layer that processed the request authenticates.
    pub fn auth_enabled(&self) -> bool {
        self.auth_enabled
    }

    /// The marker the layer left in `extensions`; `None` for a request that skipped the layer.
    pub fn of(extensions: &http::Extensions) -> Option<Self> {
        extensions.get::<Self>().copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_without_the_marker_has_none() {
        let mut extensions = http::Extensions::new();
        assert_eq!(AuthLayerApplied::of(&extensions), None);
        extensions.insert(AuthLayerApplied::new(false));
        assert_eq!(AuthLayerApplied::of(&extensions).map(|m| m.auth_enabled()), Some(false));
        extensions.insert(AuthLayerApplied::new(true));
        assert_eq!(AuthLayerApplied::of(&extensions), Some(AuthLayerApplied::new(true)));
    }
}
