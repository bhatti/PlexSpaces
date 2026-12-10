// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Outbound HTTP client trait (implementation in `plexspaces-http-client`).
//!
//! Lives in `plexspaces-common`, below both the facet crate (`HttpClientFacet`) and
//! `plexspaces-service-traits`, which depends on the facet crate; it is re-exported there.

use async_trait::async_trait;
use thiserror::Error;

pub use plexspaces_proto::common::v1::{HttpHeader, OutboundHttpRequest, OutboundHttpResponse};

/// Errors surfaced by [`OutboundHttpClient`].
#[derive(Debug, Error)]
pub enum OutboundHttpClientError {
    /// No such service link is configured.
    #[error("unknown service link: {0}")]
    UnknownLink(String),

    /// The link's circuit breaker is open after repeated failures.
    #[error("circuit open for link {link}: {detail}")]
    CircuitOpen {
        /// The link whose breaker is open.
        link: String,
        /// Why the breaker opened.
        detail: String,
    },

    /// The request path does not form a valid URL under the link's base URL.
    #[error("invalid URL: {0}")]
    InvalidUrl(String),

    /// The request failed after the link's retries.
    #[error("HTTP request failed: {0}")]
    RequestFailed(String),

    /// The response is larger than the link allows.
    #[error("response body too large")]
    BodyTooLarge,

    /// The link is restricted to other tenants (an unknown link allows no one).
    #[error("service link {link} is not available to tenant {tenant_id}")]
    TenantNotAllowed {
        /// The requested link.
        link: String,
        /// The tenant that asked.
        tenant_id: String,
    },
}

impl OutboundHttpClientError {
    /// Returns the proto error code for this error variant.
    pub fn code(&self) -> plexspaces_proto::common::v1::OutboundHttpClientErrorCode {
        use plexspaces_proto::common::v1::OutboundHttpClientErrorCode;
        match self {
            OutboundHttpClientError::UnknownLink(_) => {
                OutboundHttpClientErrorCode::OutboundHttpErrorUnknownLink
            }
            OutboundHttpClientError::CircuitOpen { .. } => {
                OutboundHttpClientErrorCode::OutboundHttpErrorCircuitOpen
            }
            OutboundHttpClientError::InvalidUrl(_) => {
                OutboundHttpClientErrorCode::OutboundHttpErrorInvalidUrl
            }
            OutboundHttpClientError::RequestFailed(_) => {
                OutboundHttpClientErrorCode::OutboundHttpErrorRequestFailed
            }
            OutboundHttpClientError::BodyTooLarge => {
                OutboundHttpClientErrorCode::OutboundHttpErrorBodyTooLarge
            }
            OutboundHttpClientError::TenantNotAllowed { .. } => {
                OutboundHttpClientErrorCode::OutboundHttpErrorTenantNotAllowed
            }
        }
    }
}

/// Resilient outbound HTTP access by configured service link name.
#[async_trait]
pub trait OutboundHttpClient: Send + Sync {
    /// Perform one logical request (may retry internally).
    async fn execute(
        &self,
        link_name: &str,
        request: OutboundHttpRequest,
    ) -> Result<OutboundHttpResponse, OutboundHttpClientError>;

    /// Whether `tenant_id` may use `link_name`: the link's `allowed_tenants` list, where an
    /// empty list allows every tenant. Callers check this before `execute` on behalf of a
    /// tenant; an unknown link allows no one. Async because a forwarding client answers from
    /// the node's current client.
    async fn link_allows_tenant(&self, link_name: &str, tenant_id: &str) -> bool;

    /// Checks `link_allows_tenant` and sends, as one operation. A client that resolves its
    /// target per call (the node's forwarding client) overrides this to check and send on the
    /// same snapshot, so a link change between the two cannot let a request through unchecked.
    ///
    /// # Errors
    /// [`OutboundHttpClientError::TenantNotAllowed`] before anything is sent, else as `execute`.
    async fn execute_for_tenant(
        &self,
        link_name: &str,
        tenant_id: &str,
        request: OutboundHttpRequest,
    ) -> Result<OutboundHttpResponse, OutboundHttpClientError> {
        if !self.link_allows_tenant(link_name, tenant_id).await {
            return Err(OutboundHttpClientError::TenantNotAllowed {
                link: link_name.to_string(),
                tenant_id: tenant_id.to_string(),
            });
        }
        self.execute(link_name, request).await
    }
}
