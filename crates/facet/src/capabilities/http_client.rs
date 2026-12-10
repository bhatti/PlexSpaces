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

//! HTTP client capability facet: tenant-scoped outbound HTTP for native actors.
//!
//! ## Purpose
//! Gives a native actor the outbound HTTP a WASM guest gets through `http-fetch`: requests go
//! to a configured service link (retries, circuit breaker, fail-closed credentials, response
//! size cap) by the node's [`OutboundHttpClient`], never to an arbitrary URL.
//!
//! ## Design decisions
//! - The facet checks `link_allows_tenant` for the tenant it was attached under before every
//!   request, so a link restricted to other tenants is unusable even when the actor knows its
//!   name. Attaching without a tenant fails, like every capability facet.
//! - The client is injected by the factory; the node passes a forwarding client that resolves
//!   the current client per call, because service links are added and removed at runtime.
//!   Rejected: a fixed client (stale after a link change).
//!
//! A missing node client (no service link configured) surfaces as `LinkNotAllowed`: with no
//! client every link is unknown and no tenant may use it (fail closed).
//!
//! ## Example
//! ```rust,ignore
//! let facet = container.facet::<HttpClientFacet>()?;
//! let response = facet.request("billing", request).await?;
//! ```

use crate::capabilities::attach_scope;
use crate::{Facet, FacetError};
use async_trait::async_trait;
use plexspaces_common::outbound_http::{
    OutboundHttpClient, OutboundHttpClientError, OutboundHttpRequest, OutboundHttpResponse,
};
use std::sync::Arc;

/// Why an [`HttpClientFacet::request`] failed.
#[derive(Debug, thiserror::Error)]
pub enum HttpClientFacetError {
    /// The facet was never attached to an actor, so it has no tenant to act for.
    #[error("http_client facet is not attached")]
    NotAttached,

    /// The link exists only for other tenants, or does not exist.
    #[error("service link {link} is not available to tenant {tenant_id}")]
    LinkNotAllowed {
        /// The requested link name.
        link: String,
        /// The tenant the facet was attached under.
        tenant_id: String,
    },

    /// The client refused or failed the request.
    #[error(transparent)]
    Client(#[from] OutboundHttpClientError),
}

/// Facet that sends outbound HTTP requests through the node's service links for the tenant the
/// actor runs under; see the module documentation.
pub struct HttpClientFacet {
    client: Arc<dyn OutboundHttpClient>,
    config: serde_json::Value,
    priority: i32,
    /// The tenant of the actor, set on attach.
    tenant_id: Option<String>,
}

/// Default priority for HttpClientFacet
pub const HTTP_CLIENT_FACET_DEFAULT_PRIORITY: i32 = 20;

impl HttpClientFacet {
    /// Create a new HTTP client facet over the node's outbound client.
    pub fn new(
        client: Arc<dyn OutboundHttpClient>,
        config: serde_json::Value,
        priority: i32,
    ) -> Self {
        HttpClientFacet {
            client,
            config,
            priority,
            tenant_id: None,
        }
    }

    /// Performs one request on `link`, on behalf of the tenant the facet is attached under.
    ///
    /// ## Errors
    /// [`HttpClientFacetError::NotAttached`] before attach, `LinkNotAllowed` when the link is
    /// unknown or not open to the tenant (the client is not called), `Client` for the client's
    /// own failures.
    pub async fn request(
        &self,
        link: &str,
        request: OutboundHttpRequest,
    ) -> Result<OutboundHttpResponse, HttpClientFacetError> {
        let tenant_id = self
            .tenant_id
            .as_deref()
            .ok_or(HttpClientFacetError::NotAttached)?;
        match self
            .client
            .execute_for_tenant(link, tenant_id, request)
            .await
        {
            Ok(response) => Ok(response),
            Err(OutboundHttpClientError::TenantNotAllowed { link, tenant_id }) => {
                Err(HttpClientFacetError::LinkNotAllowed { link, tenant_id })
            }
            Err(other) => Err(other.into()),
        }
    }
}

#[async_trait]
impl Facet for HttpClientFacet {
    fn facet_type(&self) -> &str {
        "http_client"
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    async fn on_attach(
        &mut self,
        _actor_id: &str,
        config: serde_json::Value,
    ) -> Result<(), FacetError> {
        let (tenant_id, _namespace) = attach_scope("HttpClientFacet", &config)?;
        self.tenant_id = Some(tenant_id);
        Ok(())
    }

    async fn on_detach(&mut self, _actor_id: &str) -> Result<(), FacetError> {
        self.tenant_id = None;
        Ok(())
    }

    fn get_config(&self) -> serde_json::Value {
        self.config.clone()
    }

    fn get_priority(&self) -> i32 {
        self.priority
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A client with one link open to one tenant that counts the requests it executes.
    struct Fake {
        executed: AtomicUsize,
    }

    #[async_trait]
    impl OutboundHttpClient for Fake {
        async fn execute(
            &self,
            link_name: &str,
            _request: OutboundHttpRequest,
        ) -> Result<OutboundHttpResponse, OutboundHttpClientError> {
            self.executed.fetch_add(1, Ordering::SeqCst);
            if link_name == "down" {
                return Err(OutboundHttpClientError::CircuitOpen {
                    link: link_name.into(),
                    detail: "open".into(),
                });
            }
            Ok(OutboundHttpResponse {
                status: 204,
                ..Default::default()
            })
        }

        async fn link_allows_tenant(&self, link_name: &str, tenant_id: &str) -> bool {
            matches!(link_name, "billing" | "down") && tenant_id == "acme"
        }
    }

    fn facet() -> (HttpClientFacet, Arc<Fake>) {
        let fake = Arc::new(Fake {
            executed: AtomicUsize::new(0),
        });
        (HttpClientFacet::new(fake.clone(), json!({}), 20), fake)
    }

    async fn attached(tenant: &str) -> (HttpClientFacet, Arc<Fake>) {
        let (mut facet, fake) = facet();
        facet
            .on_attach("a@n", json!({"_tenant_id": tenant, "_namespace": "ns"}))
            .await
            .unwrap();
        (facet, fake)
    }

    #[tokio::test]
    async fn attaching_without_a_tenant_is_refused() {
        let (mut facet, _) = facet();
        let error = facet.on_attach("a@n", json!({})).await.unwrap_err();
        assert!(matches!(error, FacetError::InvalidConfig(_)), "{error:?}");
    }

    #[tokio::test]
    async fn a_request_before_attach_is_refused() {
        let (facet, fake) = facet();
        let error = facet
            .request("billing", Default::default())
            .await
            .unwrap_err();
        assert!(
            matches!(error, HttpClientFacetError::NotAttached),
            "{error:?}"
        );
        assert_eq!(fake.executed.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_link_open_to_the_tenant_is_executed() {
        let (facet, fake) = attached("acme").await;
        let response = facet.request("billing", Default::default()).await.unwrap();
        assert_eq!(response.status, 204);
        assert_eq!(fake.executed.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_link_closed_to_the_tenant_or_unknown_is_refused_without_calling_the_client() {
        let (facet, fake) = attached("globex").await;
        for link in ["billing", "nowhere"] {
            match facet.request(link, Default::default()).await.unwrap_err() {
                HttpClientFacetError::LinkNotAllowed { link: l, tenant_id } => {
                    assert_eq!((l.as_str(), tenant_id.as_str()), (link, "globex"));
                }
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(fake.executed.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn the_clients_failure_is_returned_typed() {
        let (facet, _) = attached("acme").await;
        let error = facet.request("down", Default::default()).await.unwrap_err();
        let circuit_open = matches!(
            &error,
            HttpClientFacetError::Client(OutboundHttpClientError::CircuitOpen { .. })
        );
        assert!(circuit_open, "{error:?}");
    }

    #[tokio::test]
    async fn detaching_forgets_the_tenant() {
        let (mut facet, _) = attached("acme").await;
        facet.on_detach("a@n").await.unwrap();
        let error = facet
            .request("billing", Default::default())
            .await
            .unwrap_err();
        assert!(
            matches!(error, HttpClientFacetError::NotAttached),
            "{error:?}"
        );
    }
}
