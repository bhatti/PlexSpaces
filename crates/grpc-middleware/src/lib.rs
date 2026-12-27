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

//! # PlexSpaces gRPC Middleware
//!
//! The authentication building blocks shared by the node's HTTP and gRPC surfaces, and the
//! single-port gRPC + HTTP server builder.
//!
//! - [`jwt`] / [`jwt_keys`]: user-token signing, validation and the one implementation that
//!   stamps verified identity headers (`JwtClaims::stamp_identity_headers`).
//! - [`node_token`]: the short-lived credential nodes present to each other.
//! - [`service_locator_auth`]: resolves, once, whether auth is on and the persistent JWT key.
//! - [`http_server`]: `GrpcHttpServerBuilder`, which serves tonic services and axum routes on
//!   one port and can wrap all gRPC services in a layer. The node uses that to apply its
//!   authentication and authorization layer (`plexspaces_node::grpc_auth`).
//! - [`http_status`]: the one gRPC-code to HTTP-status table every HTTP surface uses.
//! - [`cert_gen`]: certificate generation for mTLS and its tests.
//!
//! The node's gRPC stack (authentication, metrics, tracing, per-tenant rate limit, failed-auth
//! limit, compression) is built from tower/axum layers in `plexspaces_node`, configured under
//! `runtime.grpc`; this crate holds no interceptor chain. Inbound mTLS is not enforced by the
//! node; outbound inter-node TLS is on only when `security.mtls.enable_mtls` is set (paths from
//! the config, else the `PLEXSPACES_MTLS_*` variables), or use a TLS-terminating proxy.
//!
//! See [Security](../../docs/security.md) for the trust model.

#![warn(missing_docs)]
#![warn(clippy::all)]

pub mod cert_gen;
pub mod http_server;
pub mod http_status;
pub mod jwt;
pub mod jwt_keys;
pub mod node_token;
pub mod service_locator_auth;

pub use cert_gen::{CertGenError, CertificateGenerator, CertificatePaths};
pub use http_server::{
    grpc_web, warn_if_key_is_shared, GrpcHttpServerBuilder, ServerBuildError, TlsServerConfig,
};
pub use jwt::{
    cap_requested_namespaces, sign_jwt_with_keypair, validate_bearer_token_with_keypair,
    validate_jwt_token_with_keypair, JwtClaims, JwtClaimsExt, JwtRejection, JwtSignError,
    NamespaceGrantDenied, RejectionKind, USER_TOKEN_LEEWAY_SECS,
};
pub use jwt_keys::{JwtKeyError, JwtKeyPair};
pub use node_token::{
    peek_issuer, validate_node_token, NodeTokenMinter, NODE_TOKEN_AUDIENCE, NODE_TOKEN_ISSUER,
    NODE_TOKEN_NBF_SKEW_SECS, NODE_TOKEN_TTL_SECS,
};
pub use service_locator_auth::{cluster_seed_nodes, resolve_auth_snapshot, ResolvedAuth};

#[cfg(test)]
mod tests {
    use plexspaces_test_utils::route_scan::{RegistrationKind, RouteScan};
    use plexspaces_test_utils::source_scan::{crates_dir, rust_files_under};

    /// The registrations this crate may make, by file: `http_server.rs` merges the routes of
    /// other crates (`http_routes`) and serves gRPC through the one `fallback_service`.
    const ALLOWED: [(&str, [RegistrationKind; 2]); 1] = [(
        "http_server.rs",
        [RegistrationKind::Merge, RegistrationKind::FallbackService],
    )];

    /// This crate registers no route of its own, so it has no route table; any registration of
    /// any kind outside `ALLOWED` needs a table first (docs/security.md, "Route tables").
    #[test]
    fn the_crate_registers_no_http_route() {
        for file in rust_files_under(&crates_dir().join("grpc-middleware/src")) {
            let scan = RouteScan::of_path(&file);
            assert!(
                scan.unreadable_macros.is_empty(),
                "{}: a macro registers a route the scan cannot read",
                file.display()
            );
            let allowed: &[RegistrationKind] = ALLOWED
                .iter()
                .find(|(name, _)| file.ends_with(name))
                .map_or(&[], |(_, kinds)| kinds.as_slice());
            let flagged: Vec<_> = scan.outside(allowed).map(|r| r.kind).collect();
            assert!(
                flagged.is_empty(),
                "{} registers {flagged:?}: declare it in a route table of this crate",
                file.display()
            );
        }
    }

    #[test]
    fn the_allowlisted_registrations_exist() {
        let file = crates_dir().join("grpc-middleware/src/http_server.rs");
        let scan = RouteScan::of_path(&file);
        for (_, kinds) in &ALLOWED {
            for kind in kinds {
                assert!(
                    scan.registrations.iter().any(|r| r.kind == *kind),
                    "{kind:?} is not used"
                );
            }
        }
    }
}
