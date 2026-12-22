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

//! Pooled gRPC client channels to other nodes, with node-token authentication and optional TLS.
//!
//! - One pool per (service type, node), at most `pool_size` channels each, handed out round-robin.
//!   So open connections are bounded by `pool_size × service types × nodes`.
//! - Channels connect lazily (no TCP until the first RPC). A tonic `Channel` clone shares the
//!   same HTTP/2 connection, so bursts of concurrent calls open no extra sockets.
//! - Every call carries the node token unless the destination is unsafe; see
//!   [`NodeTokenInterceptor`].

use crate::grpc_compression::GrpcCompression;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::sync::RwLock;
use tonic::codegen::Service;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint, Identity};

/// Which gRPC service a pooled channel is for (re-exported from proto).
pub use plexspaces_proto::services::prv::ServiceName as ServiceType;

/// Supplies the bearer token a node presents to its peers.
///
/// Node-to-node calls use a short-lived token minted from the cluster's JWT key, not a forwarded
/// end-user token (which may have expired, or not exist for background work). The trait lives
/// here because the crates that hold the key depend on this one.
///
/// `bearer_token` returns the bare token (no `Bearer ` prefix) and runs once per RPC, so
/// implementations must cache. An error fails the RPC: a node never falls back to sending the
/// call unauthenticated.
pub trait NodeTokenSource: Send + Sync {
    /// The current token, minting a fresh one when the cached one is about to expire.
    fn bearer_token(&self) -> Result<String, NodeTokenError>;
}

/// Why a [`NodeTokenSource`] could not supply a token.
#[derive(Debug, thiserror::Error)]
pub enum NodeTokenError {
    /// The token cache lock was poisoned by a panic in another thread.
    #[error("token cache poisoned")]
    CachePoisoned,
    /// The token could not be signed.
    #[error("failed to sign node token: {0}")]
    Sign(#[source] Box<dyn std::error::Error + Send + Sync>),
}

/// Node authentication installed by `Node::start` when authentication is enabled.
struct NodeAuth {
    source: Arc<dyn NodeTokenSource>,
    /// Send the token over plaintext connections to [`GrpcConnectionManager::trust_peer`]s.
    allow_insecure_transport: bool,
    /// The `authorization` value built for the token last seen: the token changes about every
    /// minute, calls happen constantly, so the header is built once per token.
    header: std::sync::Mutex<
        Option<(
            String,
            tonic::metadata::MetadataValue<tonic::metadata::Ascii>,
        )>,
    >,
}

impl NodeAuth {
    fn new(source: Arc<dyn NodeTokenSource>, allow_insecure_transport: bool) -> Self {
        Self {
            source,
            allow_insecure_transport,
            header: std::sync::Mutex::new(None),
        }
    }

    /// The `authorization: Bearer <token>` value for the current node token.
    fn authorization(
        &self,
    ) -> Result<tonic::metadata::MetadataValue<tonic::metadata::Ascii>, tonic::Status> {
        let token = self
            .source
            .bearer_token()
            .map_err(|e| tonic::Status::unauthenticated(format!("node token unavailable: {e}")))?;
        let mut cached = self
            .header
            .lock()
            .map_err(|_| tonic::Status::internal("node token header cache poisoned"))?;
        if let Some((cached_token, value)) = cached.as_ref() {
            if *cached_token == token {
                return Ok(value.clone());
            }
        }
        let mut value = tonic::metadata::MetadataValue::try_from(format!("Bearer {token}"))
            .map_err(|_| tonic::Status::internal("node token is not a valid header value"))?;
        value.set_sensitive(true);
        *cached = Some((token, value.clone()));
        Ok(value)
    }
}

/// State shared by a manager and the interceptors of all its channels.
#[derive(Default)]
struct NodeAuthState {
    auth: OnceLock<NodeAuth>,
    /// Canonical addresses of peers that may receive the token over plaintext.
    trusted_peers: std::sync::RwLock<std::collections::HashSet<String>>,
}

/// Interceptor that adds the node token to calls that carry no `authorization` of their own.
///
/// # Security
/// The token authenticates this node to whoever receives it, so it is attached only when the
/// destination is safe: the connection is TLS (the peer proved a certificate of the cluster CA),
/// or the operator opted in to plaintext (`allow_insecure_node_transport`) and the peer is one
/// of the [`GrpcConnectionManager::trust_peer`]s (the configured seed nodes). A call that would
/// otherwise go out unauthenticated or to an untrusted destination fails instead
/// (`UNAUTHENTICATED`), never silently sent without credentials. With no node authentication
/// installed (authentication disabled) calls pass unchanged.
#[derive(Clone)]
pub struct NodeTokenInterceptor {
    state: Arc<NodeAuthState>,
    tls: bool,
    /// Canonical key of the peer, computed once per pool rather than per call.
    peer_key: Arc<str>,
}

impl NodeTokenInterceptor {
    fn permits_token(&self, auth: &NodeAuth) -> bool {
        self.tls
            || (auth.allow_insecure_transport
                && self
                    .state
                    .trusted_peers
                    .read()
                    .map(|peers| peers.contains(&*self.peer_key))
                    .unwrap_or(false))
    }
}

/// Writes the current OpenTelemetry context (`traceparent`) into the outgoing metadata, so a
/// trace started by a caller continues on the peer. Nothing is written without an active span or
/// when tracing is off: the process-wide propagator is OTel's no-op default until the node
/// installs one (`runtime.grpc.tracing`).
fn inject_trace_context(metadata: &mut tonic::metadata::MetadataMap) {
    struct Injector<'a>(&'a mut tonic::metadata::MetadataMap);
    impl opentelemetry::propagation::Injector for Injector<'_> {
        fn set(&mut self, key: &str, value: String) {
            if let (Ok(key), Ok(value)) = (
                tonic::metadata::MetadataKey::from_bytes(key.as_bytes()),
                tonic::metadata::MetadataValue::try_from(value),
            ) {
                self.0.insert(key, value);
            }
        }
    }
    opentelemetry::global::get_text_map_propagator(|propagator| {
        propagator.inject_context(&opentelemetry::Context::current(), &mut Injector(metadata))
    });
}

impl tonic::service::Interceptor for NodeTokenInterceptor {
    fn call(
        &mut self,
        mut request: tonic::Request<()>,
    ) -> Result<tonic::Request<()>, tonic::Status> {
        inject_trace_context(request.metadata_mut());
        if request.metadata().contains_key("authorization") {
            return Ok(request);
        }
        let Some(auth) = self.state.auth.get() else {
            return Ok(request);
        };
        if !self.permits_token(auth) {
            metrics::counter!("plexspaces_node_token_withheld_total").increment(1);
            return Err(tonic::Status::unauthenticated(
                "node token withheld: peer is not reachable over TLS or a trusted seed",
            ));
        }
        request
            .metadata_mut()
            .insert("authorization", auth.authorization()?);
        Ok(request)
    }
}

/// A channel to a peer node: a pooled [`Channel`] that authenticates with the node token.
///
/// It also carries the [`GrpcCompression`] of the manager that created it, so
/// [`grpc_client!`](crate::grpc_client) configures every typed client the same way.
#[derive(Clone)]
pub struct NodeChannel {
    inner: InterceptedService<Channel, NodeTokenInterceptor>,
    compression: GrpcCompression,
}

impl NodeChannel {
    /// Compression settings clients built on this channel use.
    pub fn compression(&self) -> &GrpcCompression {
        &self.compression
    }
}

impl Service<tonic::codegen::http::Request<tonic::body::Body>> for NodeChannel {
    type Response = <InterceptedService<Channel, NodeTokenInterceptor> as Service<
        tonic::codegen::http::Request<tonic::body::Body>,
    >>::Response;
    type Error = <InterceptedService<Channel, NodeTokenInterceptor> as Service<
        tonic::codegen::http::Request<tonic::body::Body>,
    >>::Error;
    type Future = <InterceptedService<Channel, NodeTokenInterceptor> as Service<
        tonic::codegen::http::Request<tonic::body::Body>,
    >>::Future;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: tonic::codegen::http::Request<tonic::body::Body>) -> Self::Future {
        self.inner.call(request)
    }
}

/// How long establishing a connection to a peer node may take. Channels connect lazily, so
/// without a bound an unreachable peer would hold every first RPC for the OS TCP timeout.
pub const GRPC_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// The endpoint to dial for `address` and whether it is TLS.
///
/// With a client TLS config the endpoint is always `https://`, whatever scheme the stored
/// address carried (addresses are stored as `http://`, see `dialable_node_address`): a manager
/// with TLS configured never downgrades to plaintext. Without one it is `http://`. The returned
/// flag is read back from the endpoint's own scheme, the one tonic uses to decide on TLS, so it
/// is the single source of truth for whether the node token may be attached.
fn peer_endpoint(
    address: &str,
    tls: Option<&ClientTlsConfig>,
) -> Result<(Endpoint, bool), tonic::transport::Error> {
    let endpoint = Endpoint::from_shared(plexspaces_common::dial_endpoint(address, tls.is_some()))?
        .connect_timeout(GRPC_CONNECT_TIMEOUT);
    let secure = endpoint.uri().scheme_str() == Some("https");
    let endpoint = match tls {
        Some(config) if secure => endpoint.tls_config(config.clone())?,
        _ => endpoint,
    };
    Ok((endpoint, secure))
}

/// Connection pool for a specific service type and node.
///
/// Each entry is a lazy-connected tonic `Channel`. Cloning a `Channel` is free and
/// multiplexes over the same HTTP/2 connection — no new TCP socket or FD is opened.
/// The pool grows to `pool_size` on demand; callers always receive a clone.
struct ServiceConnectionPool {
    channels: Vec<Channel>,
    pool_size: usize,
    node_address: String,
    /// Canonical key of `node_address`, computed once for the interceptors of this pool.
    peer_key: Arc<str>,
    /// Whether the channels are TLS, as decided by the scheme of the endpoint they were built
    /// from (see [`peer_endpoint`]) so the token interceptor cannot disagree with the transport.
    secure: bool,
    /// Round-robin cursor; advanced under the manager's read lock.
    next: AtomicUsize,
}

impl ServiceConnectionPool {
    fn new(node_address: String, pool_size: usize) -> Self {
        Self {
            channels: Vec::with_capacity(pool_size.max(1)),
            pool_size: pool_size.max(1),
            peer_key: plexspaces_common::canonical_node_address_key(&node_address).into(),
            node_address,
            secure: false,
            next: AtomicUsize::new(0),
        }
    }

    /// Whether the pool has reached `pool_size` channels and only hands them out from now on.
    fn is_full(&self) -> bool {
        self.channels.len() >= self.pool_size
    }

    /// Adds a channel while the pool is below `pool_size`. The endpoint (and with it the TLS
    /// client config) is built only here, never when handing out an existing channel.
    fn grow(&mut self, tls: Option<&ClientTlsConfig>) -> Result<(), tonic::transport::Error> {
        if self.is_full() {
            return Ok(());
        }
        let (endpoint, secure) = peer_endpoint(&self.node_address, tls)?;
        self.secure = secure;
        self.channels.push(endpoint.connect_lazy());
        Ok(())
    }

    /// The next channel in rotation; the pool must hold at least one.
    fn next_channel(&self) -> Channel {
        let index = self.next.fetch_add(1, Ordering::Relaxed) % self.channels.len();
        self.channels[index].clone()
    }
}

/// Pool of lazily-connected, node-authenticated channels to peer nodes.
pub struct GrpcConnectionManager {
    /// Pools by service type, then node id (so a lookup needs no allocated key).
    pools: Arc<RwLock<HashMap<ServiceType, HashMap<String, ServiceConnectionPool>>>>,
    pool_size: usize,
    /// Optional mTLS config for node-to-node connections.
    tls_config: Option<ClientTlsConfig>,
    /// Installed once when the node's signing key is known; shared with every [`NodeChannel`].
    node_auth: Arc<NodeAuthState>,
    /// Handed to every [`NodeChannel`] so its typed clients compress the same way.
    compression: GrpcCompression,
}

impl GrpcConnectionManager {
    /// Creates a connection manager without mTLS.
    pub fn new(pool_size: Option<u32>) -> Self {
        Self {
            pools: Arc::new(RwLock::new(HashMap::new())),
            pool_size: pool_size.unwrap_or(2).max(1) as usize,
            tls_config: None,
            node_auth: Arc::new(NodeAuthState::default()),
            compression: GrpcCompression::off(),
        }
    }

    /// Sets the compression the typed clients of this manager's channels use.
    pub fn with_compression(mut self, compression: GrpcCompression) -> Self {
        self.compression = compression;
        self
    }

    /// Turns on node authentication: every call without an `authorization` of its own gets
    /// the node token from `source`, subject to the destination rules of
    /// [`NodeTokenInterceptor`]. Set once rather than passed to [`new`](Self::new) because the
    /// manager is built while the services initialise, before the security configuration (and
    /// with it the JWT key) is registered. Returns `false` when already enabled.
    pub fn enable_node_auth(
        &self,
        source: Arc<dyn NodeTokenSource>,
        allow_insecure_transport: bool,
    ) -> bool {
        self.node_auth
            .auth
            .set(NodeAuth::new(source, allow_insecure_transport))
            .is_ok()
    }

    /// Marks `address` as a peer that may receive the node token over plaintext (only relevant
    /// with `allow_insecure_transport`). Call it only for addresses an operator configured.
    pub fn trust_peer(&self, address: &str) {
        if let Ok(mut peers) = self.node_auth.trusted_peers.write() {
            peers.insert(plexspaces_common::canonical_node_address_key(address));
        }
    }

    /// Configures mTLS for node-to-node connections from cert, key and CA files. Fails if a
    /// file cannot be read.
    pub fn with_mtls(
        mut self,
        ca_cert_path: &str,
        client_cert_path: &str,
        client_key_path: &str,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        // Install the ring crypto provider for rustls if not already installed.
        // rustls requires a CryptoProvider before any TLS config is built.
        let _ = rustls::crypto::ring::default_provider().install_default();

        let ca_pem = std::fs::read(ca_cert_path)
            .map_err(|e| format!("Cannot read CA cert {}: {}", ca_cert_path, e))?;
        let client_cert_pem = std::fs::read(client_cert_path)
            .map_err(|e| format!("Cannot read client cert {}: {}", client_cert_path, e))?;
        let client_key_pem = std::fs::read(client_key_path)
            .map_err(|e| format!("Cannot read client key {}: {}", client_key_path, e))?;

        let ca = Certificate::from_pem(ca_pem);
        let identity = Identity::from_pem(client_cert_pem, client_key_pem);
        self.tls_config = Some(
            ClientTlsConfig::new()
                .ca_certificate(ca)
                .identity(identity)
                .domain_name("plexspaces.local"),
        );
        Ok(self)
    }

    /// True if mTLS is configured.
    pub fn has_mtls(&self) -> bool {
        self.tls_config.is_some()
    }

    /// Get a channel for the given service type and node.
    pub async fn get_connection(
        &self,
        service_type: ServiceType,
        node_id: &str,
        node_address: &str,
    ) -> Result<NodeChannel, tonic::transport::Error> {
        // Steady state: a full pool for this address is served under the shared read lock.
        {
            let pools = self.pools.read().await;
            if let Some(pool) = pools
                .get(&service_type)
                .and_then(|nodes| nodes.get(node_id))
                .filter(|pool| pool.is_full() && pool.node_address == node_address)
            {
                return Ok(self.node_channel(pool));
            }
        }

        let mut pools = self.pools.write().await;
        let nodes = pools.entry(service_type).or_default();
        let pool = nodes.entry(node_id.to_string()).or_insert_with(|| {
            ServiceConnectionPool::new(node_address.to_string(), self.pool_size)
        });
        if pool.node_address != node_address {
            *pool = ServiceConnectionPool::new(node_address.to_string(), self.pool_size);
        }
        pool.grow(self.tls_config.as_ref())?;
        Ok(self.node_channel(pool))
    }

    /// A [`NodeChannel`] over the pool's next channel.
    fn node_channel(&self, pool: &ServiceConnectionPool) -> NodeChannel {
        NodeChannel {
            inner: InterceptedService::new(
                pool.next_channel(),
                NodeTokenInterceptor {
                    state: self.node_auth.clone(),
                    tls: pool.secure,
                    peer_key: pool.peer_key.clone(),
                },
            ),
            compression: self.compression.clone(),
        }
    }

    /// Get a channel for the ActorService on the given node.
    pub async fn get_actor_service_connection(
        &self,
        node_id: &str,
        node_address: &str,
    ) -> Result<NodeChannel, tonic::transport::Error> {
        self.get_connection(ServiceType::ServiceNameActorService, node_id, node_address)
            .await
    }

    /// Get a channel for the ApplicationService on the given node.
    pub async fn get_application_service_connection(
        &self,
        node_id: &str,
        node_address: &str,
    ) -> Result<NodeChannel, tonic::transport::Error> {
        self.get_connection(
            ServiceType::ServiceNameApplicationService,
            node_id,
            node_address,
        )
        .await
    }

    /// Get a channel for the TupleSpaceService on the given node.
    pub async fn get_tuplespace_service_connection(
        &self,
        node_id: &str,
        node_address: &str,
    ) -> Result<NodeChannel, tonic::transport::Error> {
        self.get_connection(
            ServiceType::ServiceNameTuplespaceService,
            node_id,
            node_address,
        )
        .await
    }

    /// Get a channel for the ProcessGroupService on the given node.
    pub async fn get_process_group_service_connection(
        &self,
        node_id: &str,
        node_address: &str,
    ) -> Result<NodeChannel, tonic::transport::Error> {
        self.get_connection(
            ServiceType::ServiceNameProcessGroupService,
            node_id,
            node_address,
        )
        .await
    }

    /// Get a channel for the NodeService on the given node.
    pub async fn get_node_service_connection(
        &self,
        node_id: &str,
        node_address: &str,
    ) -> Result<NodeChannel, tonic::transport::Error> {
        self.get_connection(ServiceType::ServiceNameNodeService, node_id, node_address)
            .await
    }

    /// Get a channel for the KeyValueService on the given node.
    pub async fn get_key_value_service_connection(
        &self,
        node_id: &str,
        node_address: &str,
    ) -> Result<NodeChannel, tonic::transport::Error> {
        self.get_connection(
            ServiceType::ServiceNameKeyValueService,
            node_id,
            node_address,
        )
        .await
    }

    /// Get a channel for the BlobService on the given node.
    pub async fn get_blob_service_connection(
        &self,
        node_id: &str,
        node_address: &str,
    ) -> Result<NodeChannel, tonic::transport::Error> {
        self.get_connection(ServiceType::ServiceNameBlobService, node_id, node_address)
            .await
    }

    /// Get a channel for the ServiceLinkService on the given node.
    pub async fn get_service_link_service_connection(
        &self,
        node_id: &str,
        node_address: &str,
    ) -> Result<NodeChannel, tonic::transport::Error> {
        self.get_connection(
            ServiceType::ServiceNameServiceLinkService,
            node_id,
            node_address,
        )
        .await
    }

    /// Get a channel for the MetricsService on the given node.
    pub async fn get_metrics_service_connection(
        &self,
        node_id: &str,
        node_address: &str,
    ) -> Result<NodeChannel, tonic::transport::Error> {
        self.get_connection(
            ServiceType::ServiceNameMetricsService,
            node_id,
            node_address,
        )
        .await
    }

    /// Get a channel for the ObjectRegistry service on the given node.
    pub async fn get_object_registry_service_connection(
        &self,
        node_id: &str,
        node_address: &str,
    ) -> Result<NodeChannel, tonic::transport::Error> {
        self.get_connection(
            ServiceType::ServiceNameObjectRegistry,
            node_id,
            node_address,
        )
        .await
    }

    /// Drop all pooled channels and close all connections.
    pub async fn shutdown(&self) {
        self.pools.write().await.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tonic::service::Interceptor;

    struct FixedToken(Result<&'static str, &'static str>);

    impl NodeTokenSource for FixedToken {
        fn bearer_token(&self) -> Result<String, NodeTokenError> {
            self.0
                .map(str::to_string)
                .map_err(|reason| NodeTokenError::Sign(reason.into()))
        }
    }

    fn interceptor(
        source: Option<(FixedToken, bool)>,
        tls: bool,
        trusted: &[&str],
    ) -> NodeTokenInterceptor {
        let state = Arc::new(NodeAuthState::default());
        if let Some((source, allow_insecure)) = source {
            assert!(state
                .auth
                .set(NodeAuth::new(Arc::new(source), allow_insecure))
                .is_ok());
        }
        for peer in trusted {
            state
                .trusted_peers
                .write()
                .unwrap()
                .insert(plexspaces_common::canonical_node_address_key(peer));
        }
        NodeTokenInterceptor {
            state,
            tls,
            peer_key: plexspaces_common::canonical_node_address_key("http://10.0.0.1:8000").into(),
        }
    }

    #[test]
    fn a_peer_call_carries_the_trace_of_the_call_it_serves() {
        use opentelemetry::trace::{SpanContext, SpanId, TraceContextExt, TraceFlags, TraceId};
        opentelemetry::global::set_text_map_propagator(
            opentelemetry_sdk::propagation::TraceContextPropagator::new(),
        );
        let mut i = interceptor(None, true, &[]);
        let untraced = i.call(tonic::Request::new(())).unwrap();
        assert!(untraced.metadata().get("traceparent").is_none());

        let remote = SpanContext::new(
            TraceId::from_hex("4bf92f3577b34da6a3ce929d0e0e4736").unwrap(),
            SpanId::from_hex("00f067aa0ba902b7").unwrap(),
            TraceFlags::SAMPLED,
            true,
            Default::default(),
        );
        let _attached = opentelemetry::Context::new()
            .with_remote_span_context(remote)
            .attach();
        let traced = i.call(tonic::Request::new(())).unwrap();
        assert_eq!(
            traced.metadata().get("traceparent").unwrap(),
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
        );
    }

    #[test]
    fn a_token_that_cannot_be_a_header_value_fails_the_call_instead_of_being_sent() {
        let mut i = interceptor(
            Some((FixedToken(Ok("a\r\nx-admin: true")), false)),
            true,
            &[],
        );
        let status = i.call(tonic::Request::new(())).unwrap_err();
        assert_eq!(status.code(), tonic::Code::Internal);
    }

    #[test]
    fn withholding_the_token_is_counted() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            let mut plaintext = interceptor(Some((FixedToken(Ok("abc")), false)), false, &[]);
            for _ in 0..2 {
                let status = plaintext.call(tonic::Request::new(())).unwrap_err();
                assert_eq!(status.code(), tonic::Code::Unauthenticated);
            }
            let mut tls = interceptor(Some((FixedToken(Ok("abc")), false)), true, &[]);
            assert!(tls.call(tonic::Request::new(())).is_ok());
        });
        let withheld: Vec<u64> = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(key, ..)| key.key().name() == "plexspaces_node_token_withheld_total")
            .filter_map(|(.., value)| match value {
                DebugValue::Counter(n) => Some(n),
                _ => None,
            })
            .collect();
        assert_eq!(
            withheld,
            vec![2],
            "only the two plaintext calls were withheld"
        );
    }

    #[test]
    fn a_tls_manager_dials_https_whatever_scheme_the_stored_address_has() {
        // Building a TLS endpoint needs a process-level crypto provider, as in `with_mtls`.
        let _ = rustls::crypto::ring::default_provider().install_default();
        let tls = ClientTlsConfig::new();
        for stored in ["http://node:1", "https://node:1", "node:1"] {
            let (endpoint, secure) = peer_endpoint(stored, Some(&tls)).unwrap();
            assert!(secure, "{stored}");
            assert_eq!(endpoint.uri().scheme_str(), Some("https"), "{stored}");
        }
    }

    #[test]
    fn a_manager_without_tls_dials_plaintext_and_reports_it() {
        for stored in ["http://node:1", "https://node:1", "node:1"] {
            let (endpoint, secure) = peer_endpoint(stored, None).unwrap();
            assert!(!secure, "{stored}");
            assert_eq!(endpoint.uri().scheme_str(), Some("http"), "{stored}");
        }
    }

    #[test]
    fn the_interceptor_adds_the_node_token_over_tls() {
        let mut i = interceptor(Some((FixedToken(Ok("abc")), false)), true, &[]);
        let request = i.call(tonic::Request::new(())).unwrap();
        assert_eq!(
            request.metadata().get("authorization").unwrap(),
            "Bearer abc"
        );
    }

    #[test]
    fn the_interceptor_keeps_an_authorization_the_call_already_carries() {
        let mut i = interceptor(Some((FixedToken(Ok("abc")), false)), false, &[]);
        let mut request = tonic::Request::new(());
        request
            .metadata_mut()
            .insert("authorization", "Bearer user".parse().unwrap());
        let request = i.call(request).unwrap();
        assert_eq!(
            request.metadata().get("authorization").unwrap(),
            "Bearer user"
        );
    }

    #[test]
    fn the_interceptor_passes_calls_unchanged_when_node_auth_is_off() {
        let mut i = interceptor(None, false, &[]);
        let request = i.call(tonic::Request::new(())).unwrap();
        assert!(request.metadata().get("authorization").is_none());
    }

    #[test]
    fn the_interceptor_fails_closed_when_the_token_cannot_be_minted() {
        let mut i = interceptor(Some((FixedToken(Err("no key")), false)), true, &[]);
        let status = i.call(tonic::Request::new(())).unwrap_err();
        assert_eq!(status.code(), tonic::Code::Unauthenticated);
    }

    #[test]
    fn plaintext_peers_never_get_the_token_without_the_explicit_opt_in() {
        let mut i = interceptor(
            Some((FixedToken(Ok("abc")), false)),
            false,
            &["http://10.0.0.1:8000"],
        );
        let status = i.call(tonic::Request::new(())).unwrap_err();
        assert_eq!(status.code(), tonic::Code::Unauthenticated);
    }

    #[test]
    fn with_the_opt_in_only_trusted_plaintext_peers_get_the_token() {
        let mut trusted = interceptor(
            Some((FixedToken(Ok("abc")), true)),
            false,
            &["http://10.0.0.1:8000"],
        );
        assert!(trusted.call(tonic::Request::new(())).is_ok());
        let mut untrusted = interceptor(
            Some((FixedToken(Ok("abc")), true)),
            false,
            &["http://10.0.0.9:8000"],
        );
        assert_eq!(
            untrusted.call(tonic::Request::new(())).unwrap_err().code(),
            tonic::Code::Unauthenticated
        );
    }

    #[test]
    fn node_auth_can_be_enabled_only_once() {
        let manager = GrpcConnectionManager::new(Some(1));
        assert!(manager.enable_node_auth(Arc::new(FixedToken(Ok("a"))), false));
        assert!(!manager.enable_node_auth(Arc::new(FixedToken(Ok("b"))), false));
    }

    #[tokio::test]
    async fn updates_pool_address_when_node_endpoint_changes() {
        let manager = GrpcConnectionManager::new(Some(2));

        {
            let mut pools = manager.pools.write().await;
            pools
                .entry(ServiceType::ServiceNameActorService)
                .or_default()
                .insert(
                    "node-a".to_string(),
                    ServiceConnectionPool::new("http://0.0.0.0:8093".to_string(), 2),
                );
        }

        let _ = manager
            .get_connection(
                ServiceType::ServiceNameActorService,
                "node-a",
                "http://localhost:8093",
            )
            .await;

        let pools = manager.pools.read().await;
        let pool = pool_of(&pools, ServiceType::ServiceNameActorService, "node-a");
        assert_eq!(pool.node_address, "http://localhost:8093");
    }

    fn pool_of<'a>(
        pools: &'a HashMap<ServiceType, HashMap<String, ServiceConnectionPool>>,
        service: ServiceType,
        node: &str,
    ) -> &'a ServiceConnectionPool {
        pools
            .get(&service)
            .and_then(|nodes| nodes.get(node))
            .expect("pool should exist")
    }

    #[tokio::test]
    async fn pool_grows_to_pool_size_and_rotates() {
        let manager = GrpcConnectionManager::new(Some(2));
        for _ in 0..4 {
            let _ = manager
                .get_connection(
                    ServiceType::ServiceNameActorService,
                    "node-b",
                    "http://localhost:8093",
                )
                .await;
        }
        let pools = manager.pools.read().await;
        let pool = pool_of(&pools, ServiceType::ServiceNameActorService, "node-b");
        assert_eq!(pool.channels.len(), 2, "pool must not exceed pool_size");
        assert!(pool.is_full());
    }

    #[tokio::test]
    async fn a_full_pool_is_served_under_the_read_lock_and_rotates_atomically() {
        let manager = GrpcConnectionManager::new(Some(2));
        for _ in 0..2 {
            manager
                .get_connection(
                    ServiceType::ServiceNameActorService,
                    "node-d",
                    "http://localhost:8093",
                )
                .await
                .unwrap();
        }

        // With a reader holding the lock, a write lock is unobtainable: the steady-state path
        // must not need one.
        let held = manager.pools.read().await;
        let served = tokio::time::timeout(
            Duration::from_secs(30),
            manager.get_connection(
                ServiceType::ServiceNameActorService,
                "node-d",
                "http://localhost:8093",
            ),
        )
        .await
        .expect("a full pool must not wait for the write lock")
        .unwrap();
        drop(served);

        let pool = pool_of(&held, ServiceType::ServiceNameActorService, "node-d");
        let before = pool.next.load(Ordering::Relaxed);
        drop(held);
        manager
            .get_connection(
                ServiceType::ServiceNameActorService,
                "node-d",
                "http://localhost:8093",
            )
            .await
            .unwrap();
        let pools = manager.pools.read().await;
        let after = pool_of(&pools, ServiceType::ServiceNameActorService, "node-d")
            .next
            .load(Ordering::Relaxed);
        assert_eq!(after, before + 1, "each checkout advances the cursor once");
    }

    #[test]
    fn the_node_token_header_is_built_once_per_token() {
        struct Counting(AtomicUsize);
        impl NodeTokenSource for Counting {
            fn bearer_token(&self) -> Result<String, NodeTokenError> {
                let n = self.0.fetch_add(1, Ordering::SeqCst);
                // The token changes only on the third call.
                Ok(if n < 2 { "first" } else { "second" }.to_string())
            }
        }
        let auth = NodeAuth::new(Arc::new(Counting(AtomicUsize::new(0))), false);

        let first = auth.authorization().unwrap();
        let again = auth.authorization().unwrap();
        let rotated = auth.authorization().unwrap();

        assert_eq!(first, "Bearer first");
        assert_eq!(again, "Bearer first");
        assert_eq!(rotated, "Bearer second");
        assert!(first.is_sensitive());
    }

    #[tokio::test]
    async fn new_service_type_helpers_use_distinct_pools() {
        // Each service type gets its own pool entry per node — verified by counting
        // distinct (ServiceType, node_id) keys after calling each typed helper.
        let manager = GrpcConnectionManager::new(Some(1));
        let addr = "http://localhost:9999";
        let node = "node-c";
        let _ = manager.get_key_value_service_connection(node, addr).await;
        let _ = manager.get_blob_service_connection(node, addr).await;
        let _ = manager
            .get_service_link_service_connection(node, addr)
            .await;
        let _ = manager.get_metrics_service_connection(node, addr).await;
        let _ = manager
            .get_object_registry_service_connection(node, addr)
            .await;
        let pools = manager.pools.read().await;
        // Each typed helper must have created exactly one pool entry
        for (service, label) in [
            (ServiceType::ServiceNameKeyValueService, "KeyValue"),
            (ServiceType::ServiceNameBlobService, "Blob"),
            (ServiceType::ServiceNameServiceLinkService, "ServiceLink"),
            (ServiceType::ServiceNameMetricsService, "Metrics"),
            (ServiceType::ServiceNameObjectRegistry, "ObjectRegistry"),
        ] {
            assert!(
                pools
                    .get(&service)
                    .is_some_and(|nodes| nodes.contains_key(node)),
                "{label} pool missing"
            );
        }
    }
}
