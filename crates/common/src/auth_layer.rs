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

/// Marker on a response whose authentication failure counts toward the failed-auth limiter: the
/// credential was a bad-signature, bad-format or revoked token.
///
/// Decision: a typed response extension set by the auth layers, so the limiter never reads a
/// status code or message. Expired tokens, missing credentials, 403, 429 and 503 carry no marker.
/// docs/security.md, "Failed-auth limiter".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CountedAuthFailure;

/// Request extension through which an authentication layer tells the failed-auth limiter that it
/// reached its decision about the caller (accepted, or refused for good).
///
/// Decision: the in-flight slot is freed at this signal, not at the end of the response, so slow
/// authenticated calls from one address are not refused. The receiver is a named
/// [`AuthDecisionSink`], not a closure. docs/security.md, "Failed-auth limiter".
#[derive(Clone)]
pub struct AuthDecision {
    sink: std::sync::Arc<dyn AuthDecisionSink>,
}

/// The receiver of an authentication layer's decision; the node's failed-auth limiter implements
/// it with its `DecisionSink`.
pub trait AuthDecisionSink: Send + Sync {
    /// The layer decided; `failed` is true for a refusal that counts toward the limiter. May be
    /// called more than once for one request.
    fn decided(&self, failed: bool);
}

impl AuthDecision {
    /// A signal that calls `sink.decided(counted_failure)` when the layer decides.
    pub fn new(sink: std::sync::Arc<dyn AuthDecisionSink>) -> Self {
        Self { sink }
    }

    /// Reports the decision of the layer for the request with `extensions`: `counted_failure` is
    /// true for a refusal that counts toward the limiter (see [`CountedAuthFailure`]). A request
    /// that carries no signal (no limiter in front of the layer) is left alone; what a repeated
    /// decision does is up to the sink.
    pub fn report(extensions: &http::Extensions, counted_failure: bool) {
        if let Some(signal) = extensions.get::<Self>() {
            signal.sink.decided(counted_failure);
        }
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
        assert_eq!(
            AuthLayerApplied::of(&extensions).map(|m| m.auth_enabled()),
            Some(false)
        );
        extensions.insert(AuthLayerApplied::new(true));
        assert_eq!(
            AuthLayerApplied::of(&extensions),
            Some(AuthLayerApplied::new(true))
        );
    }

    /// Records every decision it is told about.
    #[derive(Default)]
    struct Recorded(std::sync::Mutex<Vec<bool>>);

    impl AuthDecisionSink for Recorded {
        fn decided(&self, failed: bool) {
            self.0.lock().unwrap().push(failed);
        }
    }

    #[test]
    fn a_reported_decision_reaches_the_sink_of_the_request() {
        let sink = std::sync::Arc::new(Recorded::default());
        let mut extensions = http::Extensions::new();
        extensions.insert(AuthDecision::new(sink.clone()));

        AuthDecision::report(&extensions, true);
        AuthDecision::report(&extensions, false);

        assert_eq!(*sink.0.lock().unwrap(), vec![true, false]);
    }

    #[test]
    fn a_request_without_a_signal_reports_to_no_sink() {
        let sink = std::sync::Arc::new(Recorded::default());
        let mut other_request = http::Extensions::new();
        other_request.insert(AuthDecision::new(sink.clone()));

        AuthDecision::report(&http::Extensions::new(), true);

        assert!(sink.0.lock().unwrap().is_empty());
    }
}
