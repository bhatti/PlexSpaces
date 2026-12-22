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

//! A stub peer node: real `ApplicationService` and `ServiceLinkService` gRPC servers whose
//! answers a test configures and whose received calls it can read.
//!
//! # Purpose
//! Code that asks a peer node (the dashboard's live application status, its forwarded service
//! link list) dials the peer's address from the cluster node table. A test that registers this
//! peer's [`StubPeer::address`] as the node address exercises the real dialing, metadata and
//! paging code against a server it fully controls, and asserts afterwards which calls reached it
//! (and so which nodes were never dialed).
//!
//! # Scope
//! One server per [`StubPeer`] serves both services on one loopback port. The services it does
//! not need (`UndeployApplication`, the service link writes) answer `UNIMPLEMENTED`; the deploy
//! service is not served. The port is bound by the stub itself (port 0), so it cannot be taken by
//! another process between reserving and binding, which
//! [`reserve_free_port`](crate::net::reserve_free_port) cannot rule out.
//!
//! # Examples
//! ```rust,no_run
//! # async fn doc() {
//! use plexspaces_test_utils::stub_peers::{StubPeer, StubPeerConfig};
//! let peer = StubPeer::start(StubPeerConfig::default()).await;
//! // register `peer.address()` as the address of a node in the node table, run the code under
//! // test, then read what the peer received:
//! assert!(peer.calls().is_empty());
//! # }
//! ```

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use plexspaces_proto::application::v1::application_service_server::{
    ApplicationService, ApplicationServiceServer,
};
use plexspaces_proto::application::v1::{
    ApplicationInfo, GetApplicationStatusRequest, GetApplicationStatusResponse,
    ListApplicationsRequest, ListApplicationsResponse, UndeployApplicationRequest,
    UndeployApplicationResponse,
};
use plexspaces_proto::node::v1::service_link_service_server::{
    ServiceLinkService, ServiceLinkServiceServer,
};
use plexspaces_proto::node::v1::{
    AddServiceLinkRequest, AddServiceLinkResponse, GetServiceLinkRequest, GetServiceLinkResponse,
    ListServiceLinksRequest, ListServiceLinksResponse, RemoveServiceLinkRequest, ServiceLinkConfig,
};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Request, Response, Status};

/// What a [`StubPeer`] answers.
#[derive(Debug, Clone, Default)]
pub struct StubPeerConfig {
    /// The applications the peer knows, by the `application_id` a caller asks for. Any other id
    /// is answered `NOT_FOUND`.
    pub applications: HashMap<String, ApplicationInfo>,
    /// The service links the peer lists, one inner vector per page. The first page is asked with
    /// an empty page token; the token of every following page is its index.
    pub service_link_pages: Vec<Vec<ServiceLinkConfig>>,
}

/// One call that reached a [`StubPeer`].
#[derive(Debug, Clone)]
pub struct PeerCall {
    /// The gRPC method, e.g. `"GetApplicationStatus"` or `"ListServiceLinks"`.
    pub method: &'static str,
    /// What the call asked for: the application id, or the page token of a link list.
    pub subject: String,
    /// The metadata the caller sent (its request context headers, authorization).
    pub metadata: tonic::metadata::MetadataMap,
}

/// A running stub peer. Dropping it stops the server.
#[derive(Debug)]
pub struct StubPeer {
    address: String,
    calls: Arc<Mutex<Vec<PeerCall>>>,
    /// `None` once [`Self::shutdown`] has stopped it.
    server: Option<JoinHandle<()>>,
}

impl StubPeer {
    /// Starts the peer on a free loopback port and returns once it is accepting connections
    /// (the socket is bound before this returns, so a client that connects at once is queued).
    ///
    /// # Panics
    /// If the loopback interface cannot bind a socket, which no test can continue without.
    pub async fn start(config: StubPeerConfig) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the loopback interface must be able to bind a port");
        let address = format!(
            "http://{}",
            listener
                .local_addr()
                .expect("a bound listener has a local address")
        );
        let calls = Arc::new(Mutex::new(Vec::new()));
        let state = Arc::new(PeerState {
            config,
            calls: Arc::clone(&calls),
        });
        let server = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(ApplicationServiceServer::new(StubApplications(Arc::clone(
                    &state,
                ))))
                .add_service(ServiceLinkServiceServer::new(StubServiceLinks(state)))
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
                .expect("the stub peer serves until it is stopped");
        });
        Self {
            address,
            calls,
            server: Some(server),
        }
    }

    /// The address to register as the peer's node address (`http://127.0.0.1:<port>`).
    pub fn address(&self) -> &str {
        &self.address
    }

    /// Every call received so far, in arrival order.
    pub fn calls(&self) -> Vec<PeerCall> {
        self.calls
            .lock()
            .expect("the call log is never poisoned")
            .clone()
    }

    /// The `subject` of every received call of `method`, in arrival order.
    pub fn subjects_of(&self, method: &str) -> Vec<String> {
        self.calls()
            .into_iter()
            .filter(|call| call.method == method)
            .map(|call| call.subject)
            .collect()
    }

    /// Stops the server and waits until it is gone; a client that dials it afterwards is refused.
    pub async fn shutdown(mut self) {
        if let Some(server) = self.server.take() {
            server.abort();
            // The abort is the expected end; only the join matters.
            let _ = server.await;
        }
    }
}

impl Drop for StubPeer {
    fn drop(&mut self) {
        if let Some(server) = &self.server {
            server.abort();
        }
    }
}

/// What both services share: the answers and the call log.
struct PeerState {
    config: StubPeerConfig,
    calls: Arc<Mutex<Vec<PeerCall>>>,
}

impl PeerState {
    fn record<T>(&self, method: &'static str, subject: String, request: &Request<T>) {
        self.calls
            .lock()
            .expect("the call log is never poisoned")
            .push(PeerCall {
                method,
                subject,
                metadata: request.metadata().clone(),
            });
    }
}

struct StubApplications(Arc<PeerState>);

#[tonic::async_trait]
impl ApplicationService for StubApplications {
    async fn undeploy_application(
        &self,
        _: Request<UndeployApplicationRequest>,
    ) -> Result<Response<UndeployApplicationResponse>, Status> {
        Err(Status::unimplemented("the stub peer does not undeploy"))
    }

    async fn list_applications(
        &self,
        request: Request<ListApplicationsRequest>,
    ) -> Result<Response<ListApplicationsResponse>, Status> {
        self.0.record("ListApplications", String::new(), &request);
        let mut applications: Vec<ApplicationInfo> =
            self.0.config.applications.values().cloned().collect();
        applications.sort_by(|left, right| left.application_id.cmp(&right.application_id));
        Ok(Response::new(ListApplicationsResponse {
            request_id: request.into_inner().request_id,
            applications,
        }))
    }

    async fn get_application_status(
        &self,
        request: Request<GetApplicationStatusRequest>,
    ) -> Result<Response<GetApplicationStatusResponse>, Status> {
        let application_id = request.get_ref().application_id.clone();
        self.0
            .record("GetApplicationStatus", application_id.clone(), &request);
        let info = self
            .0
            .config
            .applications
            .get(&application_id)
            .ok_or_else(|| Status::not_found(format!("Application not found: {application_id}")))?;
        Ok(Response::new(GetApplicationStatusResponse {
            request_id: request.into_inner().request_id,
            application: Some(info.clone()),
            ..Default::default()
        }))
    }
}

struct StubServiceLinks(Arc<PeerState>);

#[tonic::async_trait]
impl ServiceLinkService for StubServiceLinks {
    async fn add_service_link(
        &self,
        _: Request<AddServiceLinkRequest>,
    ) -> Result<Response<AddServiceLinkResponse>, Status> {
        Err(Status::unimplemented(
            "the stub peer keeps no writable links",
        ))
    }

    async fn remove_service_link(
        &self,
        _: Request<RemoveServiceLinkRequest>,
    ) -> Result<Response<()>, Status> {
        Err(Status::unimplemented(
            "the stub peer keeps no writable links",
        ))
    }

    async fn get_service_link(
        &self,
        _: Request<GetServiceLinkRequest>,
    ) -> Result<Response<GetServiceLinkResponse>, Status> {
        Err(Status::unimplemented("the stub peer lists links only"))
    }

    async fn list_service_links(
        &self,
        request: Request<ListServiceLinksRequest>,
    ) -> Result<Response<ListServiceLinksResponse>, Status> {
        let token = request.get_ref().page_token.clone();
        self.0.record("ListServiceLinks", token.clone(), &request);
        let pages = &self.0.config.service_link_pages;
        let index = if token.is_empty() {
            0
        } else {
            token
                .parse::<usize>()
                .map_err(|_| Status::invalid_argument("unknown page token"))?
        };
        let links = match pages.get(index) {
            Some(page) => page.clone(),
            None if index == 0 => Vec::new(),
            None => return Err(Status::invalid_argument("unknown page token")),
        };
        let next_page_token = if index + 1 < pages.len() {
            (index + 1).to_string()
        } else {
            String::new()
        };
        Ok(Response::new(ListServiceLinksResponse {
            request_id: request.into_inner().request_id,
            links,
            next_page_token,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_proto::application::v1::application_service_client::ApplicationServiceClient;
    use plexspaces_proto::node::v1::service_link_service_client::ServiceLinkServiceClient;

    fn link(name: &str) -> ServiceLinkConfig {
        ServiceLinkConfig {
            name: name.to_string(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn the_peer_answers_configured_applications_and_records_the_calls() {
        let config = StubPeerConfig {
            applications: HashMap::from([(
                "billing".to_string(),
                ApplicationInfo {
                    version: "7".to_string(),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        let peer = StubPeer::start(config).await;
        let mut client = ApplicationServiceClient::connect(peer.address().to_string())
            .await
            .expect("the peer accepts connections");

        let known = client
            .get_application_status(GetApplicationStatusRequest {
                application_id: "billing".to_string(),
                ..Default::default()
            })
            .await
            .expect("a configured application is answered");
        let unknown = client
            .get_application_status(GetApplicationStatusRequest {
                application_id: "ledger".to_string(),
                ..Default::default()
            })
            .await
            .expect_err("an unknown application is not found");

        assert_eq!(
            known.into_inner().application.expect("the row").version,
            "7"
        );
        assert_eq!(unknown.code(), tonic::Code::NotFound);
        assert_eq!(
            peer.subjects_of("GetApplicationStatus"),
            ["billing", "ledger"]
        );
    }

    #[tokio::test]
    async fn service_links_come_in_pages_chained_by_token() {
        let peer = StubPeer::start(StubPeerConfig {
            service_link_pages: vec![vec![link("a"), link("b")], vec![link("c")]],
            ..Default::default()
        })
        .await;
        let mut client = ServiceLinkServiceClient::connect(peer.address().to_string())
            .await
            .expect("the peer accepts connections");

        let first = client
            .list_service_links(ListServiceLinksRequest::default())
            .await
            .unwrap();
        let first = first.into_inner();
        let second = client
            .list_service_links(ListServiceLinksRequest {
                page_token: first.next_page_token.clone(),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_inner();
        let bad = client
            .list_service_links(ListServiceLinksRequest {
                page_token: "9".to_string(),
                ..Default::default()
            })
            .await
            .expect_err("a token that is no page is refused");

        assert_eq!(first.links.len(), 2);
        assert_eq!(first.next_page_token, "1");
        assert_eq!(second.links[0].name, "c");
        assert_eq!(second.next_page_token, "");
        assert_eq!(bad.code(), tonic::Code::InvalidArgument);
    }

    #[tokio::test]
    async fn a_stopped_peer_refuses_connections() {
        let peer = StubPeer::start(StubPeerConfig::default()).await;
        let address = peer.address().to_string();

        peer.shutdown().await;

        let refused = ApplicationServiceClient::connect(address)
            .await
            .err()
            .unwrap();
        assert_eq!(refused.to_string(), "transport error");
    }
}
