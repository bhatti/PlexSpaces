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

//! gRPC wire compression for node servers and node-to-node clients.
//!
//! # Purpose
//! Compression happens inside tonic's message codec, so it is a property of each generated
//! server and client, not of an interceptor (which only sees metadata). [`GrpcCompression`]
//! is the single place that turns `runtime.grpc.compression` into the tonic settings, and
//! [`grpc_server!`](crate::grpc_server) / [`grpc_client!`](crate::grpc_client) apply it.
//!
//! # Architecture Context
//! - Servers: every service the node registers is built with `grpc_server!`.
//! - Clients: every [`NodeChannel`](crate::NodeChannel) carries the settings of the
//!   [`GrpcConnectionManager`](crate::GrpcConnectionManager) that made it, and
//!   `grpc_client!` builds the typed client with them.
//!
//! # Negotiation
//! Responses are compressed only when the caller advertised the encoding in
//! `grpc-accept-encoding`. tonic cannot negotiate request compression, so a node compresses
//! requests only in `ENABLED` mode, once every peer accepts them (see
//! [`GrpcCompressionMode`]).
//!
//! The configured algorithm is the one used for requests. A response uses the first encoding
//! the caller advertised (tonic's choice); every node can decode both gzip and zstd.
//!
//! tonic has no size threshold: every message is compressed once the mode asks for it.

use plexspaces_proto::node::v1::{
    GrpcCompressionAlgorithm, GrpcCompressionConfig, GrpcCompressionMode,
};
use tonic::codec::CompressionEncoding;

/// Encodings a compressing node understands, whichever one it sends.
const ACCEPTED: [CompressionEncoding; 2] = [CompressionEncoding::Gzip, CompressionEncoding::Zstd];

/// Compression settings of one node, derived from [`GrpcCompressionConfig`].
///
/// # Examples
/// ```rust
/// use plexspaces_actor::GrpcCompression;
///
/// assert!(!GrpcCompression::off().is_enabled());
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrpcCompression {
    accepted: &'static [CompressionEncoding],
    response: Option<CompressionEncoding>,
    request: Option<CompressionEncoding>,
}

impl GrpcCompression {
    /// No compression: nothing is advertised, accepted or sent.
    pub fn off() -> Self {
        Self {
            accepted: &[],
            response: None,
            request: None,
        }
    }

    /// Settings for `config`; `None` is [`Self::off`].
    pub fn from_config(config: Option<&GrpcCompressionConfig>) -> Self {
        let Some(config) = config else {
            return Self::off();
        };
        let encoding = match config.algorithm() {
            GrpcCompressionAlgorithm::GrpcCompressionAlgorithmZstd => CompressionEncoding::Zstd,
            GrpcCompressionAlgorithm::GrpcCompressionAlgorithmGzip
            | GrpcCompressionAlgorithm::GrpcCompressionAlgorithmUnspecified => {
                CompressionEncoding::Gzip
            }
        };
        match config.mode() {
            GrpcCompressionMode::GrpcCompressionModeOff
            | GrpcCompressionMode::GrpcCompressionModeUnspecified => Self::off(),
            GrpcCompressionMode::GrpcCompressionModeAcceptOnly => Self {
                accepted: &ACCEPTED,
                response: Some(encoding),
                request: None,
            },
            GrpcCompressionMode::GrpcCompressionModeEnabled => Self {
                accepted: &ACCEPTED,
                response: Some(encoding),
                request: Some(encoding),
            },
        }
    }

    /// Whether the node accepts compressed messages at all.
    pub fn is_enabled(&self) -> bool {
        !self.accepted.is_empty()
    }

    /// Encodings the node decodes: requests on a server, responses on a client.
    pub fn accepted(&self) -> &'static [CompressionEncoding] {
        self.accepted
    }

    /// Encoding a server uses for responses to callers that advertise it.
    pub fn response_encoding(&self) -> Option<CompressionEncoding> {
        self.response
    }

    /// Encoding a client uses for the requests it sends.
    pub fn request_encoding(&self) -> Option<CompressionEncoding> {
        self.request
    }
}

impl Default for GrpcCompression {
    fn default() -> Self {
        Self::off()
    }
}

/// Applies a [`GrpcCompression`] to a generated tonic server (`XServer::new(service)`).
///
/// ```ignore
/// let server = plexspaces_actor::grpc_server!(ActorServiceServer::new(svc), compression);
/// ```
#[macro_export]
macro_rules! grpc_server {
    ($server:expr, $compression:expr) => {{
        let compression: &$crate::GrpcCompression = &$compression;
        let mut server = $server;
        for encoding in compression.accepted() {
            server = server.accept_compressed(*encoding);
        }
        if let Some(encoding) = compression.response_encoding() {
            server = server.send_compressed(encoding);
        }
        server
    }};
}

/// Builds a generated tonic client over a [`NodeChannel`](crate::NodeChannel) with the
/// compression settings of the manager that produced the channel.
///
/// ```ignore
/// let client = plexspaces_actor::grpc_client!(ActorServiceClient, channel);
/// ```
#[macro_export]
macro_rules! grpc_client {
    ($($client:ident)::+, $channel:expr) => {{
        let channel: $crate::NodeChannel = $channel;
        let compression = channel.compression().clone();
        let mut client = $($client)::+::new(channel);
        for encoding in compression.accepted() {
            client = client.accept_compressed(*encoding);
        }
        if let Some(encoding) = compression.request_encoding() {
            client = client.send_compressed(encoding);
        }
        client
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(
        mode: GrpcCompressionMode,
        algorithm: GrpcCompressionAlgorithm,
    ) -> GrpcCompressionConfig {
        GrpcCompressionConfig {
            mode: mode as i32,
            algorithm: algorithm as i32,
        }
    }

    #[test]
    fn unset_unspecified_and_off_do_nothing() {
        for compression in [
            GrpcCompression::from_config(None),
            GrpcCompression::from_config(Some(&GrpcCompressionConfig::default())),
            GrpcCompression::from_config(Some(&config(
                GrpcCompressionMode::GrpcCompressionModeOff,
                GrpcCompressionAlgorithm::GrpcCompressionAlgorithmZstd,
            ))),
        ] {
            assert_eq!(compression, GrpcCompression::off());
            assert!(!compression.is_enabled());
            assert!(compression.accepted().is_empty());
            assert_eq!(compression.response_encoding(), None);
            assert_eq!(compression.request_encoding(), None);
        }
    }

    #[test]
    fn accept_only_accepts_everything_and_never_compresses_requests() {
        let compression = GrpcCompression::from_config(Some(&config(
            GrpcCompressionMode::GrpcCompressionModeAcceptOnly,
            GrpcCompressionAlgorithm::GrpcCompressionAlgorithmZstd,
        )));
        assert!(compression.is_enabled());
        assert_eq!(compression.accepted(), &ACCEPTED);
        assert_eq!(
            compression.response_encoding(),
            Some(CompressionEncoding::Zstd)
        );
        assert_eq!(compression.request_encoding(), None);
    }

    #[test]
    fn enabled_compresses_requests_and_unspecified_algorithm_is_gzip() {
        let compression = GrpcCompression::from_config(Some(&config(
            GrpcCompressionMode::GrpcCompressionModeEnabled,
            GrpcCompressionAlgorithm::GrpcCompressionAlgorithmUnspecified,
        )));
        assert_eq!(
            compression.response_encoding(),
            Some(CompressionEncoding::Gzip)
        );
        assert_eq!(
            compression.request_encoding(),
            Some(CompressionEncoding::Gzip)
        );
    }
}
