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

//! Factory for the HTTP client facet and the forwarding client it is built over.

use std::sync::Arc;

use async_trait::async_trait;
use plexspaces_common::outbound_http::{
    OutboundHttpClient, OutboundHttpClientError, OutboundHttpRequest, OutboundHttpResponse,
};
use plexspaces_facet::{Facet, FacetError, FacetFactory, FacetMetadata};
use serde_json::Value;

use super::config::config_priority;
use crate::ServiceLocator;

/// An [`OutboundHttpClient`] that forwards each call to the locator's current client.
///
/// Service links are added and removed at runtime and each change replaces the node's client
/// (or removes it when no link is left), so a facet must not keep one. Without a client every
/// link is unknown and no tenant may use it. Rejected: a fixed client in the facet (stale
/// after a link change) and a new "client source" trait (this implements the existing one).
pub struct LocatorOutboundHttpClient {
    service_locator: Arc<dyn ServiceLocator>,
}

impl LocatorOutboundHttpClient {
    /// Creates the forwarding client over the node's locator.
    pub fn new(service_locator: Arc<dyn ServiceLocator>) -> Self {
        Self { service_locator }
    }

    /// The client registered on the node's `ClientsManager` right now; links can change at
    /// runtime, so it is looked up on every call.
    async fn current(&self) -> Option<Arc<dyn OutboundHttpClient>> {
        self.service_locator
            .get_clients_manager()
            .await?
            .outbound_http_client()
            .await
    }
}

#[async_trait]
impl OutboundHttpClient for LocatorOutboundHttpClient {
    async fn execute(
        &self,
        link_name: &str,
        request: OutboundHttpRequest,
    ) -> Result<OutboundHttpResponse, OutboundHttpClientError> {
        match self.current().await {
            Some(client) => client.execute(link_name, request).await,
            None => Err(OutboundHttpClientError::UnknownLink(link_name.to_string())),
        }
    }

    async fn link_allows_tenant(&self, link_name: &str, tenant_id: &str) -> bool {
        match self.current().await {
            Some(client) => client.link_allows_tenant(link_name, tenant_id).await,
            None => false,
        }
    }

    async fn execute_for_tenant(
        &self,
        link_name: &str,
        tenant_id: &str,
        request: OutboundHttpRequest,
    ) -> Result<OutboundHttpResponse, OutboundHttpClientError> {
        // One lookup: the check and the send see the same client.
        match self.current().await {
            Some(client) => {
                client
                    .execute_for_tenant(link_name, tenant_id, request)
                    .await
            }
            None => Err(OutboundHttpClientError::TenantNotAllowed {
                link: link_name.to_string(),
                tenant_id: tenant_id.to_string(),
            }),
        }
    }
}

/// Factory for creating HttpClientFacet instances
///
/// ## Purpose
/// Creates HttpClientFacet instances over the node's outbound HTTP client (pass a
/// [`LocatorOutboundHttpClient`] so link changes are seen).
pub struct HttpClientFacetFactory {
    client: Arc<dyn OutboundHttpClient>,
}

impl HttpClientFacetFactory {
    /// Creates the factory; every facet it makes shares `client`.
    pub fn new(client: Arc<dyn OutboundHttpClient>) -> Self {
        Self { client }
    }
}

#[async_trait]
impl FacetFactory for HttpClientFacetFactory {
    async fn create(&self, config: Value) -> Result<Box<dyn Facet>, FacetError> {
        use plexspaces_facet::capabilities::http_client::{
            HttpClientFacet, HTTP_CLIENT_FACET_DEFAULT_PRIORITY,
        };

        let priority = config_priority(&config, HTTP_CLIENT_FACET_DEFAULT_PRIORITY);

        Ok(Box::new(HttpClientFacet::new(
            Arc::clone(&self.client),
            config,
            priority,
        )))
    }

    fn metadata(&self) -> FacetMetadata {
        FacetMetadata {
            facet_type: "http_client".to_string(),
            attached_at: std::time::Instant::now(),
            config: serde_json::Value::Null,
            priority:
                plexspaces_facet::capabilities::http_client::HTTP_CLIENT_FACET_DEFAULT_PRIORITY,
        }
    }
}
