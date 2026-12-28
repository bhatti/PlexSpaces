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

//! Authenticated gRPC channel to a node for the CLI.
//!
//! A node with authentication enabled requires a user token on every RPC. The CLI sends the
//! token named by `PLEXSPACES_TOKEN` (an API token or session JWT) as a bearer token; without
//! it, calls to such a node fail with `UNAUTHENTICATED` and the node's message says why.

use anyhow::{Context, Result};
use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint, Uri};

/// Environment variable holding the user token the CLI presents.
pub const TOKEN_ENV: &str = "PLEXSPACES_TOKEN";

/// Adds `authorization: Bearer <PLEXSPACES_TOKEN>` to every call when the token is set.
#[derive(Clone)]
pub struct BearerToken(Option<tonic::metadata::MetadataValue<tonic::metadata::Ascii>>);

impl BearerToken {
    fn from_token(token: Option<&str>) -> Result<Self> {
        let value = token
            .filter(|t| !t.is_empty())
            .map(|t| format!("Bearer {t}").parse())
            .transpose()
            .map_err(|_| anyhow::anyhow!("{TOKEN_ENV} is not a valid header value"))?;
        Ok(Self(value))
    }
}

impl tonic::service::Interceptor for BearerToken {
    fn call(
        &mut self,
        mut request: tonic::Request<()>,
    ) -> Result<tonic::Request<()>, tonic::Status> {
        if let Some(value) = &self.0 {
            request
                .metadata_mut()
                .insert("authorization", value.clone());
        }
        Ok(request)
    }
}

/// Environment variable naming a PEM file with the CA certificate(s) that sign the node's TLS
/// certificate. Required to dial an `https://` node (no system roots are consulted).
pub const TLS_CA_ENV: &str = "PLEXSPACES_TLS_CA";

/// Environment variable that, set to `true`, lets the CLI send the user token to a non-loopback
/// node over plaintext HTTP/2. Anyone on the network path can read and replay such a token.
pub const ALLOW_PLAINTEXT_TOKEN_ENV: &str = "PLEXSPACES_ALLOW_PLAINTEXT_TOKEN";

/// How long to wait for the TCP and TLS handshake before giving up on a node.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a whole HTTP request to a node may take, an upload of the largest app included.
const HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(600);

/// What the CLI is configured to present and trust when it dials a node.
#[derive(Default)]
pub(crate) struct ConnectSettings {
    pub(crate) token: Option<String>,
    pub(crate) tls_ca_path: Option<PathBuf>,
    pub(crate) allow_plaintext_token: bool,
}

// Hand-written so a `{:?}` of the settings can never print the bearer token.
impl std::fmt::Debug for ConnectSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectSettings")
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("tls_ca_path", &self.tls_ca_path)
            .field("allow_plaintext_token", &self.allow_plaintext_token)
            .finish()
    }
}

impl ConnectSettings {
    fn from_env() -> Self {
        let non_empty = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        Self {
            token: non_empty(TOKEN_ENV),
            tls_ca_path: non_empty(TLS_CA_ENV).map(PathBuf::from),
            allow_plaintext_token: non_empty(ALLOW_PLAINTEXT_TOKEN_ENV)
                .is_some_and(|v| v.eq_ignore_ascii_case("true")),
        }
    }
}

/// True for `localhost` and loopback IPs, the only plaintext peers that cannot be eavesdropped
/// on from the network.
fn is_loopback_host(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// A node address (`host:port`, `http://host:port` or `https://host:port`) and the transport it
/// may be reached over.
struct NodeAddr {
    url: String,
    host: String,
    scheme: Option<String>,
}

/// How a node is reached, once the settings allow it.
enum Transport {
    Plaintext,
    /// TLS, trusting only this CA (PEM).
    Tls {
        ca_pem: Vec<u8>,
    },
}

impl NodeAddr {
    fn parse(node_addr: &str) -> Result<Self> {
        let url = if node_addr.contains("://") {
            node_addr.trim_end_matches('/').to_string()
        } else {
            format!("http://{node_addr}")
        };
        let uri: Uri = url.parse().context("Invalid node address")?;
        let host = uri.host().context("Node address has no host")?.to_string();
        Ok(Self {
            url,
            host,
            scheme: uri.scheme_str().map(str::to_string),
        })
    }

    /// Fails closed: a user token is never sent in plaintext to a non-loopback host unless
    /// [`ALLOW_PLAINTEXT_TOKEN_ENV`] says so, and `https://` needs the CA from [`TLS_CA_ENV`].
    /// The same rules apply to gRPC and HTTP requests.
    fn transport(&self, node_addr: &str, settings: &ConnectSettings) -> Result<Transport> {
        match self.scheme.as_deref() {
            Some("https") => {
                let ca_path = settings.tls_ca_path.as_ref().with_context(|| {
                    format!("{node_addr} uses TLS; set {TLS_CA_ENV} to the PEM file of the CA that signed the node certificate")
                })?;
                let ca_pem = std::fs::read(ca_path).with_context(|| {
                    format!("Cannot read {TLS_CA_ENV} file {}", ca_path.display())
                })?;
                Ok(Transport::Tls { ca_pem })
            }
            Some("http") => {
                if settings.token.is_some()
                    && !settings.allow_plaintext_token
                    && !is_loopback_host(&self.host)
                {
                    anyhow::bail!(
                        "refusing to send {TOKEN_ENV} in plaintext to {}; use an https:// node address \
                         with {TLS_CA_ENV}, or set {ALLOW_PLAINTEXT_TOKEN_ENV}=true to accept the risk",
                        self.host
                    );
                }
                Ok(Transport::Plaintext)
            }
            other => {
                anyhow::bail!("unsupported node address scheme {other:?}; use http:// or https://")
            }
        }
    }
}

/// Builds the endpoint for `node_addr`; see [`NodeAddr::transport`] for what it refuses.
fn build_endpoint(node_addr: &str, settings: &ConnectSettings) -> Result<Endpoint> {
    let addr = NodeAddr::parse(node_addr)?;
    let endpoint = Endpoint::from_shared(addr.url.clone())
        .context("Invalid node address")?
        .connect_timeout(CONNECT_TIMEOUT);

    match addr.transport(node_addr, settings)? {
        Transport::Plaintext => Ok(endpoint),
        Transport::Tls { ca_pem } => {
            // Building a TLS config panics without a process-level crypto provider.
            let _ = rustls::crypto::ring::default_provider().install_default();
            let tls = ClientTlsConfig::new()
                .ca_certificate(Certificate::from_pem(ca_pem))
                .domain_name(addr.host);
            endpoint
                .tls_config(tls)
                .context("Invalid TLS configuration")
        }
    }
}

/// An HTTP client for a node's REST routes, with the user token and transport rules of
/// [`connect`].
pub struct NodeHttp {
    /// Sends `authorization: Bearer <PLEXSPACES_TOKEN>` on every request when the token is set.
    pub client: reqwest::Client,
    /// The node's base URL without a trailing slash.
    pub base_url: String,
}

/// An HTTP client for the node at `node_addr`, configured like [`connect`]: the same token, the
/// same refusal to send it in plaintext to a remote host, and `https://` trusting only the CA
/// from [`TLS_CA_ENV`]. It never follows redirects, so the token cannot be forwarded elsewhere.
pub fn http_client(node_addr: &str) -> Result<NodeHttp> {
    http_client_with(node_addr, &ConnectSettings::from_env())
}

/// Like [`http_client`] but sending `token` (a JWT the CLI signed itself) instead of
/// `PLEXSPACES_TOKEN`; the plaintext and TLS rules are the same, so it is never sent in the clear
/// to a remote host.
pub fn http_client_for_token(node_addr: &str, token: &str) -> Result<NodeHttp> {
    http_client_with(
        node_addr,
        &ConnectSettings {
            token: Some(token.to_string()),
            ..ConnectSettings::from_env()
        },
    )
}

pub(crate) fn http_client_with(node_addr: &str, settings: &ConnectSettings) -> Result<NodeHttp> {
    let addr = NodeAddr::parse(node_addr)?;
    let mut builder = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(HTTP_REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none());

    if let Transport::Tls { ca_pem } = addr.transport(node_addr, settings)? {
        let certificate = reqwest::Certificate::from_pem(&ca_pem)
            .with_context(|| format!("{TLS_CA_ENV} does not hold a PEM certificate"))?;
        builder = builder
            .tls_built_in_root_certs(false)
            .add_root_certificate(certificate);
    }

    if let Some(token) = settings.token.as_deref().filter(|t| !t.is_empty()) {
        let mut value = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| anyhow::anyhow!("{TOKEN_ENV} is not a valid header value"))?;
        value.set_sensitive(true);
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::AUTHORIZATION, value);
        builder = builder.default_headers(headers);
    }

    Ok(NodeHttp {
        client: builder.build().context("Failed to build the HTTP client")?,
        base_url: addr.url,
    })
}

/// A channel to the node at `node_addr` that carries the user token (`PLEXSPACES_TOKEN`).
///
/// `node_addr` is `host:port` (plaintext) or a full `http://` / `https://` URL. See
/// [`TLS_CA_ENV`] and [`ALLOW_PLAINTEXT_TOKEN_ENV`] for the transport-security settings.
pub async fn connect(node_addr: &str) -> Result<InterceptedService<Channel, BearerToken>> {
    let settings = ConnectSettings::from_env();
    let bearer = BearerToken::from_token(settings.token.as_deref())?;
    let channel = build_endpoint(node_addr, &settings)?
        .connect()
        .await
        .context("Failed to connect to node")?;
    Ok(InterceptedService::new(channel, bearer))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tonic::service::Interceptor;

    #[test]
    fn the_token_is_sent_as_a_bearer_authorization() {
        let mut interceptor = BearerToken::from_token(Some("abc")).unwrap();
        let request = interceptor.call(tonic::Request::new(())).unwrap();
        assert_eq!(
            request.metadata().get("authorization").unwrap(),
            "Bearer abc"
        );
    }

    #[test]
    fn without_a_token_calls_are_left_alone() {
        for token in [None, Some("")] {
            let mut interceptor = BearerToken::from_token(token).unwrap();
            let request = interceptor.call(tonic::Request::new(())).unwrap();
            assert!(request.metadata().get("authorization").is_none());
        }
    }

    #[test]
    fn an_unprintable_token_is_an_error() {
        let err = BearerToken::from_token(Some("a\nb")).err().unwrap();
        assert_eq!(
            err.to_string(),
            format!("{TOKEN_ENV} is not a valid header value")
        );
    }

    fn with_token() -> ConnectSettings {
        ConnectSettings {
            token: Some("secret".into()),
            ..Default::default()
        }
    }

    #[test]
    fn loopback_nodes_get_the_token_in_plaintext() {
        for addr in [
            "localhost:8000",
            "127.0.0.1:8000",
            "[::1]:8000",
            "http://localhost:8000",
        ] {
            assert!(build_endpoint(addr, &with_token()).is_ok(), "{addr}");
        }
    }

    #[test]
    fn a_token_is_not_sent_in_plaintext_to_a_remote_node() {
        for addr in [
            "node1.example.com:8000",
            "10.1.2.3:8000",
            "http://node1.example.com:8000",
        ] {
            let error = build_endpoint(addr, &with_token()).unwrap_err().to_string();
            assert!(error.contains("refusing"), "{addr}: {error}");
        }
    }

    #[test]
    fn plaintext_to_a_remote_node_needs_the_explicit_opt_in_or_no_token() {
        let allowed = ConnectSettings {
            allow_plaintext_token: true,
            ..with_token()
        };
        assert!(build_endpoint("node1.example.com:8000", &allowed).is_ok());
        assert!(build_endpoint("node1.example.com:8000", &ConnectSettings::default()).is_ok());
    }

    #[test]
    fn https_needs_a_readable_ca_file() {
        let missing = build_endpoint("https://node1.example.com:8000", &with_token())
            .unwrap_err()
            .to_string();
        assert!(missing.contains(TLS_CA_ENV), "{missing}");

        let unreadable = ConnectSettings {
            tls_ca_path: Some(PathBuf::from("/nonexistent/ca.pem")),
            ..with_token()
        };
        let error = build_endpoint("https://node1.example.com:8000", &unreadable).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("Cannot read {TLS_CA_ENV} file /nonexistent/ca.pem")
        );
    }

    #[test]
    fn https_with_a_ca_is_accepted_for_a_remote_node() {
        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("ca.pem");
        let generated =
            rcgen::generate_simple_self_signed(vec!["node1.example.com".into()]).unwrap();
        std::fs::write(&ca, generated.cert.pem()).unwrap();
        let settings = ConnectSettings {
            tls_ca_path: Some(ca),
            ..with_token()
        };
        let endpoint = build_endpoint("https://node1.example.com:8000", &settings).unwrap();
        assert_eq!(endpoint.uri().scheme_str(), Some("https"));
    }

    #[test]
    fn other_schemes_are_rejected() {
        let error =
            build_endpoint("ftp://localhost:8000", &ConnectSettings::default()).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported node address scheme Some(\"ftp\"); use http:// or https://"
        );
    }

    #[test]
    fn the_http_client_applies_the_same_plaintext_rules_as_the_grpc_channel() {
        for addr in ["localhost:8000", "127.0.0.1:8000", "http://[::1]:8000"] {
            assert!(http_client_with(addr, &with_token()).is_ok(), "{addr}");
        }
        for addr in ["node1.example.com:8000", "http://10.1.2.3:8000"] {
            let error = http_client_with(addr, &with_token())
                .err()
                .unwrap()
                .to_string();
            assert!(error.contains("refusing"), "{addr}: {error}");
        }
        let allowed = ConnectSettings {
            allow_plaintext_token: true,
            ..with_token()
        };
        assert!(http_client_with("node1.example.com:8000", &allowed).is_ok());
        assert!(http_client_with("node1.example.com:8000", &ConnectSettings::default()).is_ok());
        let error = http_client_with("ftp://localhost:8000", &ConnectSettings::default())
            .err()
            .unwrap();
        assert_eq!(
            error.to_string(),
            "unsupported node address scheme Some(\"ftp\"); use http:// or https://"
        );
    }

    #[test]
    fn the_http_client_base_url_has_a_scheme_and_no_trailing_slash() {
        let plain = http_client_with("localhost:8000", &ConnectSettings::default()).unwrap();
        assert_eq!(plain.base_url, "http://localhost:8000");
        let url = http_client_with("http://localhost:8000/", &ConnectSettings::default()).unwrap();
        assert_eq!(url.base_url, "http://localhost:8000");
    }

    #[test]
    fn the_http_client_over_https_needs_a_ca_that_is_a_pem_certificate() {
        let missing = http_client_with("https://node1.example.com:8000", &with_token())
            .err()
            .unwrap()
            .to_string();
        assert!(missing.contains(TLS_CA_ENV), "{missing}");

        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("ca.pem");
        std::fs::write(&ca, "not a certificate").unwrap();
        let garbage = ConnectSettings {
            tls_ca_path: Some(ca.clone()),
            ..with_token()
        };
        let error = http_client_with("https://node1.example.com:8000", &garbage)
            .err()
            .unwrap();
        assert_eq!(
            error.to_string(),
            format!("{TLS_CA_ENV} does not hold a PEM certificate")
        );

        let generated =
            rcgen::generate_simple_self_signed(vec!["node1.example.com".into()]).unwrap();
        std::fs::write(&ca, generated.cert.pem()).unwrap();
        let settings = ConnectSettings {
            tls_ca_path: Some(ca),
            ..with_token()
        };
        let client = http_client_with("https://node1.example.com:8000", &settings).unwrap();
        assert_eq!(client.base_url, "https://node1.example.com:8000");
    }

    #[test]
    fn debug_output_never_contains_the_token() {
        let settings = ConnectSettings {
            token: Some("s3cret-token".into()),
            ..Default::default()
        };
        let printed = format!("{settings:?}");
        assert!(!printed.contains("s3cret-token"), "{printed}");
        assert!(printed.contains("<redacted>"), "{printed}");
    }

    #[test]
    fn an_unprintable_token_is_refused_by_the_http_client_too() {
        let settings = ConnectSettings {
            token: Some("a\nb".into()),
            ..Default::default()
        };
        let error = http_client_with("localhost:8000", &settings).err().unwrap();
        assert_eq!(
            error.to_string(),
            format!("{TOKEN_ENV} is not a valid header value")
        );
    }
}
