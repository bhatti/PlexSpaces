// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Shared gRPC channel builder of the SDK clients.

//! One place that decides how an SDK gRPC client dials a node: TLS/mTLS and the bearer token.
//! [`NodeClient`](crate::node_client::NodeClient) and
//! [`ShardGroupClientGrpc`](crate::shard_group::ShardGroupClientGrpc) take a
//! [`GrpcClientConfig`] instead of each growing its own token and TLS arguments.
//!
//! # Design decisions
//! - The scheme follows the transport (`dial_endpoint`), never the stored address, so a
//!   configured TLS client cannot be downgraded by an `http://` address.
//! - A token is never sent over plaintext unless the caller opts in with
//!   [`GrpcClientConfig::allow_insecure_transport`] (local development): a bearer token on an
//!   unencrypted hop is a credential leak, and the node's own `NodeTokenInterceptor` applies
//!   the same rule to node-to-node calls.
//! - The token is attached by a tonic interceptor to every call that has no `authorization`
//!   of its own, so callers cannot forget it on one RPC.

use anyhow::{bail, Context, Result};
use tonic::metadata::{Ascii, MetadataValue};
use tonic::service::interceptor::InterceptedService;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint, Identity};
use tonic::{Request, Status};

/// How long dialing may take before the connect fails.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// A channel that adds the configured bearer token to every call.
pub type AuthedChannel = InterceptedService<Channel, BearerInterceptor>;

/// TLS material of a client; PEM bytes, read once from files.
#[derive(Clone)]
struct TlsMaterial {
    ca_pem: Vec<u8>,
    /// Client certificate and key for mTLS.
    identity: Option<(Vec<u8>, Vec<u8>)>,
    /// Name the server certificate must match; the URI host when `None`.
    domain: Option<String>,
}

/// How an SDK gRPC client reaches a node.
///
/// ```no_run
/// # async fn run() -> anyhow::Result<()> {
/// use plexspaces_sdk::GrpcClientConfig;
/// let config = GrpcClientConfig::new()
///     .with_bearer_token("eyJ...")
///     .with_tls_files("certs/ca.pem", Some(("certs/client.pem", "certs/client.key")))?;
/// let channel = config.connect("node-1.example.com:9001").await?;
/// # let _ = channel; Ok(()) }
/// ```
#[derive(Clone, Default)]
pub struct GrpcClientConfig {
    token: Option<String>,
    tls: Option<TlsMaterial>,
    allow_insecure_transport: bool,
}

impl GrpcClientConfig {
    /// A config with no token and no TLS (plaintext, anonymous): only for a node with auth off.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sends `token` as `authorization: Bearer <token>` on every call.
    pub fn with_bearer_token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }

    /// Dials over TLS, trusting `ca_pem_path`; `identity` is the (certificate, key) pair of an
    /// mTLS client. Fails when a file cannot be read.
    pub fn with_tls_files(
        mut self,
        ca_pem_path: &str,
        identity: Option<(&str, &str)>,
    ) -> Result<Self> {
        let read = |path: &str| {
            std::fs::read(path).with_context(|| format!("cannot read TLS file {path}"))
        };
        self.tls = Some(TlsMaterial {
            ca_pem: read(ca_pem_path)?,
            identity: identity
                .map(|(cert, key)| Ok::<_, anyhow::Error>((read(cert)?, read(key)?)))
                .transpose()?,
            domain: self.tls.and_then(|tls| tls.domain),
        });
        Ok(self)
    }

    /// Overrides the name the server certificate must match (default: the address host).
    /// Needed when nodes present a certificate for a cluster name, not their DNS name.
    pub fn with_tls_domain(mut self, domain: impl Into<String>) -> Self {
        if let Some(tls) = self.tls.as_mut() {
            tls.domain = Some(domain.into());
        }
        self
    }

    /// Allows the token to travel over plaintext. For local development only.
    pub fn allow_insecure_transport(mut self) -> Self {
        self.allow_insecure_transport = true;
        self
    }

    /// Dials `address` and returns a channel that authenticates every call.
    pub async fn connect(&self, address: &str) -> Result<AuthedChannel> {
        let tls = self.tls.is_some();
        if self.token.is_some() && !tls && !self.allow_insecure_transport {
            bail!(
                "refusing to send a bearer token over plaintext to {address}: configure TLS \
                 (with_tls_files) or opt in with allow_insecure_transport for local development"
            );
        }
        let mut endpoint = Endpoint::from_shared(plexspaces_common::dial_endpoint(address, tls))
            .with_context(|| format!("invalid node address {address}"))?
            .connect_timeout(CONNECT_TIMEOUT);
        if let Some(material) = &self.tls {
            let mut config =
                ClientTlsConfig::new().ca_certificate(Certificate::from_pem(&material.ca_pem));
            if let Some((cert, key)) = &material.identity {
                config = config.identity(Identity::from_pem(cert, key));
            }
            if let Some(domain) = &material.domain {
                config = config.domain_name(domain.clone());
            }
            endpoint = endpoint.tls_config(config)?;
        }
        let channel = endpoint
            .connect()
            .await
            .with_context(|| format!("failed to connect to {address}"))?;
        Ok(InterceptedService::new(channel, self.interceptor()?))
    }

    fn interceptor(&self) -> Result<BearerInterceptor> {
        let header = self
            .token
            .as_deref()
            .map(|token| {
                format!("Bearer {token}")
                    .parse::<MetadataValue<Ascii>>()
                    .context("the bearer token is not a valid header value")
            })
            .transpose()?;
        Ok(BearerInterceptor { header })
    }
}

/// Adds `authorization: Bearer <token>` to every call that has none of its own.
#[derive(Clone)]
pub struct BearerInterceptor {
    header: Option<MetadataValue<Ascii>>,
}

impl tonic::service::Interceptor for BearerInterceptor {
    fn call(&mut self, mut request: Request<()>) -> Result<Request<()>, Status> {
        if let Some(header) = &self.header {
            if !request.metadata().contains_key("authorization") {
                request
                    .metadata_mut()
                    .insert("authorization", header.clone());
            }
        }
        Ok(request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tonic::service::Interceptor;

    #[test]
    fn the_interceptor_adds_the_token_unless_the_call_has_its_own() {
        let mut interceptor = GrpcClientConfig::new()
            .with_bearer_token("abc")
            .interceptor()
            .unwrap();

        let plain = interceptor.call(Request::new(())).unwrap();
        assert_eq!(plain.metadata().get("authorization").unwrap(), "Bearer abc");

        let mut own = Request::new(());
        own.metadata_mut()
            .insert("authorization", "Bearer other".parse().unwrap());
        assert_eq!(
            interceptor
                .call(own)
                .unwrap()
                .metadata()
                .get("authorization")
                .unwrap(),
            "Bearer other"
        );
    }

    #[test]
    fn without_a_token_the_interceptor_adds_nothing() {
        let mut interceptor = GrpcClientConfig::new().interceptor().unwrap();
        assert!(interceptor
            .call(Request::new(()))
            .unwrap()
            .metadata()
            .get("authorization")
            .is_none());
    }

    #[test]
    fn a_token_that_is_not_a_header_value_is_refused() {
        assert!(GrpcClientConfig::new()
            .with_bearer_token("a\nb")
            .interceptor()
            .is_err());
    }

    #[tokio::test]
    async fn a_token_is_refused_over_plaintext_unless_opted_in() {
        let error = GrpcClientConfig::new()
            .with_bearer_token("abc")
            .connect("127.0.0.1:1")
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(
            error.contains("refusing to send a bearer token over plaintext"),
            "{error}"
        );

        // Opted in: it gets as far as dialing, which fails because nothing listens.
        let error = GrpcClientConfig::new()
            .with_bearer_token("abc")
            .allow_insecure_transport()
            .connect("127.0.0.1:1")
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("failed to connect"), "{error}");
    }

    #[test]
    fn a_missing_tls_file_names_the_path() {
        let error = GrpcClientConfig::new()
            .with_tls_files("/no/such/ca.pem", None)
            .err()
            .unwrap();
        assert!(error.to_string().contains("/no/such/ca.pem"));
    }
}
