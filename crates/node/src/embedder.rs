// SPDX-License-Identifier: AGPL-3.0-or-later
//! What an application that embeds the node adds to it: gRPC services and HTTP routes that are
//! served on the node's port behind the node's own authentication.
//!
//! # Purpose
//! The node refuses to serve a method it has no access policy for. An embedder declares the
//! policy of its methods in its protos (`plexspaces.security.v1.access`, see
//! `proto/plexspaces/v1/security/access.proto`) and hands the node the service together with its
//! descriptor set, so the rule lives beside the method and the node's own table is never edited.
//!
//! # Architecture Context
//! [`crate::NodeBuilder::with_grpc_service`] and [`crate::NodeBuilder::with_http_route`] collect
//! the registrations here; `Node::start` mounts them next to the built-in services. gRPC reads
//! the declarations through [`crate::grpc_auth::AccessPolicies`], and an HTTP route names the
//! gRPC method whose declaration it stands for, so both transports use the same rule.

use plexspaces_grpc_middleware::GrpcHttpServerBuilder;

/// What a mount closure may add to the node's server: gRPC services only. A builder that also
/// took HTTP routes would let an embedder serve routes that skip the node's authentication; those
/// go through `NodeBuilder::with_http_route`, which gates them.
pub struct ServiceMount {
    pub(crate) builder: GrpcHttpServerBuilder,
}

impl ServiceMount {
    /// Adds a tonic gRPC service (wrap it with `plexspaces_grpc_middleware::grpc_web` for
    /// browsers).
    pub fn service<S>(mut self, svc: S) -> Self
    where
        S: tower::Service<
                tonic::codegen::http::Request<tonic::body::Body>,
                Response = tonic::codegen::http::Response<tonic::body::Body>,
                Error = std::convert::Infallible,
            > + tonic::server::NamedService
            + Clone
            + Send
            + Sync
            + 'static,
        S::Future: Send + 'static,
    {
        self.builder = self.builder.grpc_service(svc);
        self
    }
}

/// Mounts one embedder service on the node's server.
pub(crate) type Mount = Box<dyn FnOnce(ServiceMount) -> ServiceMount + Send>;

/// The registrations of an embedder, taken by `Node::start`.
#[derive(Default)]
pub struct EmbedderExtensions {
    /// Encoded `FileDescriptorSet`s describing the mounted services.
    pub(crate) descriptor_sets: Vec<Vec<u8>>,
    pub(crate) mounts: Vec<Mount>,
    /// HTTP routes with the gRPC method (`/package.Service/Method`) each stands for.
    pub(crate) http_routes: Vec<(String, axum::Router)>,
}
