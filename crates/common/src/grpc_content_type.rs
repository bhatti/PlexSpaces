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

//! The one classifier of a request or response `content-type` as gRPC, gRPC-Web or neither.
//!
//! ## Purpose
//! The HTTP server's route split, the gRPC auth layer, the stream-expiry frame and the failed-auth
//! limiter must agree on what a gRPC call is, so they all read the type through [`GrpcKind`].

use http::{header, HeaderMap};

const GRPC: &str = "application/grpc";
const GRPC_WEB: &str = "application/grpc-web";
const GRPC_WEB_TEXT: &str = "application/grpc-web-text";

/// The wire flavour a `content-type` names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrpcKind {
    /// `application/grpc` (HTTP/2 with trailers), with or without a `+proto` style suffix.
    Grpc,
    /// `application/grpc-web`: trailers travel in the body.
    Web,
    /// `application/grpc-web-text`: base64 body, trailers in the body.
    WebText,
}

impl GrpcKind {
    /// The kind of `content_type`, or `None` when it is not a gRPC type.
    pub fn of_content_type(content_type: &str) -> Option<Self> {
        // The longest prefix is tested first: `grpc-web-text` starts with `grpc-web`, which
        // starts with `grpc`.
        if content_type.starts_with(GRPC_WEB_TEXT) {
            Some(Self::WebText)
        } else if content_type.starts_with(GRPC_WEB) {
            Some(Self::Web)
        } else if content_type.starts_with(GRPC) {
            Some(Self::Grpc)
        } else {
            None
        }
    }

    /// The kind named by the `content-type` header, or `None` for a missing or other type.
    pub fn of_headers(headers: &HeaderMap) -> Option<Self> {
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(Self::of_content_type)
    }

    /// Whether the kind is one of the gRPC-Web flavours (no HTTP trailers).
    pub fn is_web(self) -> bool {
        matches!(self, Self::Web | Self::WebText)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_content_type_maps_to_its_kind() {
        let cases = [
            ("application/grpc", Some(GrpcKind::Grpc)),
            ("application/grpc+proto", Some(GrpcKind::Grpc)),
            ("application/grpc-web", Some(GrpcKind::Web)),
            ("application/grpc-web+proto", Some(GrpcKind::Web)),
            ("application/grpc-web-text+proto", Some(GrpcKind::WebText)),
            ("application/json", None),
            ("", None),
        ];
        for (content_type, kind) in cases {
            assert_eq!(
                GrpcKind::of_content_type(content_type),
                kind,
                "{content_type}"
            );
        }
    }

    #[test]
    fn only_the_web_kinds_are_web() {
        assert!(!GrpcKind::Grpc.is_web());
        assert!(GrpcKind::Web.is_web() && GrpcKind::WebText.is_web());
    }

    #[test]
    fn the_header_is_read_and_a_missing_one_is_not_grpc() {
        let mut headers = HeaderMap::new();
        assert_eq!(GrpcKind::of_headers(&headers), None);
        headers.insert(
            header::CONTENT_TYPE,
            "application/grpc-web+proto".parse().unwrap(),
        );
        assert_eq!(GrpcKind::of_headers(&headers), Some(GrpcKind::Web));
    }
}
