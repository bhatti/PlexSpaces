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

//! Blob storage wiring of a node: the blob service and its REST endpoints.
//!
//! Blob storage is optional. The service itself is built by [`crate::blob_startup`] and the REST
//! router by [`crate::blob_http_router`]; this module only decides when they start and where the
//! node keeps their handles.

use super::config::resolve_blob_http_port;
use super::definition::Node;
use super::error::NodeError;
use std::sync::Arc;

impl Node {
    /// Initialize blob service via [`crate::blob_startup`] and store on this node.
    ///
    /// Returns `Arc<BlobService>` on success. Caller (`start`) treats failure as optional when
    /// object storage is unavailable.
    pub(super) async fn init_blob_service(
        &self,
    ) -> Result<Arc<plexspaces_blob::BlobService>, NodeError> {
        let blob_config = {
            let release_spec = self.release_spec.read().await;
            crate::blob_startup::blob_config_from_release_spec(release_spec.as_ref())
        };
        let db_url = self.get_shared_database_url().await;
        let locator = self.service_locator.clone();

        // The embedded rustfs subprocess serves on blob_http_port (same port as blob REST).
        let embedded_port = resolve_blob_http_port(&self.config);

        let (service_arc, embedded_store) =
            crate::blob_startup::create_and_register_blob_service(
                locator,
                &db_url,
                blob_config,
                embedded_port,
            )
            .await
            .map_err(|e| NodeError::ConfigError(e.to_string()))?;
        {
            let mut blob_service_guard = self.blob_service.write().await;
            *blob_service_guard = Some(service_arc.clone());
        }
        if let Some(store) = embedded_store {
            let mut store_guard = self._embedded_object_store.write().await;
            *store_guard = Some(store);
        }
        Ok(service_arc)
    }

    /// Initialize the blob service; the node starts without blob storage if that fails
    /// (e.g. backend unreachable).
    pub(super) async fn init_optional_blob_service(
        &self,
    ) -> Option<Arc<plexspaces_blob::BlobService>> {
        match self.init_blob_service().await {
            Ok(service) => Some(service),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "Blob service unavailable (e.g. S3-compatible backend not running or bucket missing). Node will start without blob storage."
                );
                None
            }
        }
    }

    /// Serve the blob REST endpoints on `blob_http_port`, behind the node's HTTP authentication.
    ///
    /// Not started for the `embedded` backend: the embedded object store itself owns that port,
    /// so it is outside the failed-auth limiter (docs/security.md, "Failed-auth limiter").
    /// A bind failure is logged and the node continues without blob REST endpoints.
    pub(super) async fn start_blob_http_server(
        &self,
        blob_service: Option<&Arc<plexspaces_blob::BlobService>>,
        auth: crate::blob_http_router::BlobHttpAuth,
        failed_auth: Option<&crate::failed_auth_limiter::FailedAuthGuard>,
        control: &super::start::ListenerControl,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let blob_service = blob_service?;
        let backend = {
            let release_spec = self.release_spec.read().await;
            crate::blob_startup::blob_config_from_release_spec(release_spec.as_ref()).backend
        };
        if backend == "embedded" {
            return None;
        }

        let host = self
            .config
            .listen_addr
            .parse::<std::net::SocketAddr>()
            .map(|addr| addr.ip())
            .unwrap_or_else(|_| std::net::Ipv4Addr::LOCALHOST.into());
        let http_addr = std::net::SocketAddr::new(host, resolve_blob_http_port(&self.config));
        // Counted like every other request, so the shutdown drain waits for a blob transfer.
        let router = super::in_flight_layer::count_in_flight_requests(
            crate::blob_http_router::limited_blob_router(blob_service.clone(), auth, failed_auth),
            control.in_flight.clone(),
        );
        match crate::blob_http_router::serve_blob_router(
            router,
            http_addr,
            control.limits,
            control.tls.clone(),
            control.stop.clone(),
        )
        .await
        {
            Ok(handle) => Some(handle),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    addr = %http_addr,
                    "Could not bind blob HTTP server; blob HTTP endpoints will be unavailable"
                );
                None
            }
        }
    }
}
