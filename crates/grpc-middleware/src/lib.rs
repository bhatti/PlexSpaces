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
//! ## Purpose
//! The authentication building blocks shared by the node's HTTP and gRPC surfaces, and the
//! single-port gRPC + HTTP server builder.
//!
//! ## Architecture Context
//! - [`jwt`] / [`jwt_keys`]: user-token signing, validation and the one implementation that
//!   stamps verified identity headers (`JwtClaims::stamp_identity_headers`).
//! - [`node_token`]: the short-lived credential nodes present to each other.
//! - [`service_locator_auth`]: resolves, once, whether auth is on and the persistent JWT key.
//! - [`http_server`]: `GrpcHttpServerBuilder`, which serves tonic services and axum routes on
//!   one port and can wrap all gRPC services in a layer. The node uses that to apply its
//!   authentication and authorization layer (`plexspaces_node::grpc_auth`).
//! - [`http_status`]: the one gRPC-code to HTTP-status table every HTTP surface uses.
//! - [`cert_gen`], [`observability`]: certificate generation and the Prometheus endpoint.
//!
//! - [`chain`] and the interceptors ([`auth`], [`metrics`], [`tracing_interceptor`],
//!   [`rate_limit`], [`retry`], [`compression`]): a composable, proto-configured interceptor
//!   chain. These are library building blocks; the node does NOT wire `InterceptorChain` or
//!   `AuthInterceptor` into its gRPC servers.
//!
//! The node's production gRPC authentication is `plexspaces_node::grpc_auth` (a method policy
//! table plus JWTs for users and node tokens for peers). Inbound mTLS is not enforced by the
//! node; outbound inter-node TLS is on only when `security.mtls.enable_mtls` is set (paths from
//! the config, else the `PLEXSPACES_MTLS_*` variables), or use a TLS-terminating proxy.
//!
//! See [Security](../../docs/security.md) for the trust model.

#![warn(missing_docs)]
#![warn(clippy::all)]

pub mod auth;
pub mod cert_gen;
pub mod chain;
pub mod compression;
pub mod http_server;
pub mod http_status;
pub mod jwt;
pub mod jwt_keys;
pub mod method_labels;
pub mod metrics;
pub mod node_token;
pub mod observability;
pub mod rate_limit;
pub mod retry;
pub mod service_locator_auth;
pub mod tracing_interceptor;

pub use auth::AuthInterceptor;
pub use cert_gen::{CertGenError, CertificateGenerator, CertificatePaths};
pub use chain::{Interceptor, InterceptorChain, InterceptorError};
pub use compression::CompressionInterceptor;
pub use http_server::{GrpcHttpServerBuilder, MtlsServerConfig, ServerBuildError};
pub use jwt::{
    cap_requested_namespaces, sign_jwt_with_keypair, validate_bearer_token_with_keypair,
    validate_jwt_token_with_keypair, JwtClaims, NamespaceGrantDenied, AUTH_REQUIRED_HINT,
};
pub use jwt_keys::{JwtKeyError, JwtKeyPair};
pub use method_labels::{MethodLabels, MAX_METRIC_LABELS};
pub use metrics::MetricsInterceptor;
pub use node_token::{
    peek_issuer, validate_node_token, NodeTokenMinter, NODE_TOKEN_AUDIENCE, NODE_TOKEN_ISSUER,
    NODE_TOKEN_NBF_SKEW_SECS, NODE_TOKEN_TTL_SECS,
};
pub use observability::{metrics_handler, ObservabilityError, ObservabilityManager};
pub use rate_limit::RateLimitInterceptor;
pub use retry::RetryInterceptor;
pub use service_locator_auth::{cluster_seed_nodes, resolve_auth_snapshot};
pub use tracing_interceptor::TracingInterceptor;

/// Result type for interceptor operations
pub type Result<T> = std::result::Result<T, InterceptorError>;
