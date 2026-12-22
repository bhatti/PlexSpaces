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

//! gRPC service implementation for SchedulingService.

use crate::capacity_tracker::CapacityTracker;
use crate::state_store::{SchedulingStateStore, SchedulingStoreError};
use plexspaces_actor::{AuthenticatedNodeCall, NodeCallKind, RequestContext, RequestContextExt};
use plexspaces_channel::Channel;
use plexspaces_proto::{
    common::v1::Message,
    prost_types,
    scheduling::v1::{
        scheduling_service_server::SchedulingService, GetNodeCapacityRequest,
        GetNodeCapacityResponse, GetSchedulingStatusRequest, GetSchedulingStatusResponse,
        ListNodeCapacitiesRequest, ListNodeCapacitiesResponse, NodeCapacityEntry,
        ScheduleActorRequest, ScheduleActorResponse, SchedulingRequest, SchedulingStatus,
    },
};
use prost::Message as ProstMessage;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::SystemTime;
use tonic::{Request, Response, Status};

/// `INTERNAL` with a fixed text naming the `operation`; the error goes to the log only.
///
/// Design decision: a store or runtime error can carry SQL, file paths, table names or another
/// tenant's names, so it never reaches the caller. Rejected: rendering the error into the
/// status "for debugging" (the log has it with the request's span).
pub fn internal_failure(operation: &str, error: &dyn std::fmt::Display) -> Status {
    tracing::error!(%error, operation, "service operation failed");
    Status::internal(format!("{operation} failed"))
}

/// SchedulingService gRPC implementation
pub struct SchedulingServiceImpl {
    /// State store for scheduling requests
    state_store: Arc<dyn SchedulingStateStore>,
    /// Channel for publishing scheduling requests
    request_channel: Arc<dyn Channel>,
    /// Capacity tracker for node capacity queries
    capacity_tracker: Arc<CapacityTracker>,
}

impl SchedulingServiceImpl {
    /// Create a new scheduling service implementation
    ///
    /// Tenant, namespace and the caller's namespace grant come from the auth layer's verified
    /// identity headers, and whether the node authenticates from the layer's
    /// [`plexspaces_actor::AuthLayerApplied`] marker on each request: the service has no
    /// service locator to ask, and needs no frozen switch of its own.
    pub fn new(
        state_store: Arc<dyn SchedulingStateStore>,
        request_channel: Arc<dyn Channel>,
        capacity_tracker: Arc<CapacityTracker>,
    ) -> Self {
        Self {
            state_store,
            request_channel,
            capacity_tracker,
        }
    }

    /// The caller's context from the verified request metadata, authorized for its FINAL
    /// namespace: the scheduling requests of a caller live in its own tenant and namespace, so an
    /// empty namespace is refused for a caller without a wildcard or admin grant, and the
    /// returned context keeps the grant (`derive_in_namespace`) instead of an unrestricted copy.
    ///
    /// Decision: the shared builder requires the layer's
    /// [`plexspaces_actor::AuthLayerApplied`] marker, which also says whether the node
    /// authenticates. A request without it skipped the layer (an in-process caller) and is
    /// `Unauthenticated`, so identity headers nobody verified are never trusted. Rejected
    /// alternative: a constructor flag with the node's switch (a second source of the same fact,
    /// and it could not tell a layer-processed request from a bypassing one).
    fn caller_context<T>(request: &Request<T>) -> Result<RequestContext, Status> {
        plexspaces_actor::grpc_request_context::authorized_context_from_metadata(
            request.metadata(),
            request.extensions(),
            &HashMap::new(),
            plexspaces_actor::FallbackStatus::Unauthenticated,
            "",
        )
    }

    /// The cross-tenant scope for cluster-infrastructure reads (node capacities).
    ///
    /// Granted only on positive proof: the auth layer's [`AuthenticatedNodeCall`] extension for
    /// an `Internal` node call. A missing tenant header proves nothing (it is also what a
    /// request that skipped the layer looks like), so everything else is denied, including
    /// every call on a node running without authentication, where no layer vouches for anyone.
    fn infrastructure_context<T>(&self, request: &Request<T>) -> Result<RequestContext, Status> {
        let internal_node_call = request
            .extensions()
            .get::<AuthenticatedNodeCall>()
            .is_some_and(|call| call.kind() == NodeCallKind::Internal);
        if !internal_node_call {
            return Err(Status::permission_denied(
                "node capacity is cluster infrastructure and is only available to peer nodes",
            ));
        }
        // system-scope: cluster capacity is node topology, readable only on the proof of an
        // internal node call (checked above), never in a tenant's scope.
        Ok(RequestContext::system_admin())
    }

    /// Publishes a stored request to the `scheduling:requests` channel.
    async fn publish_request(&self, scheduling_request: &SchedulingRequest) -> Result<(), Status> {
        let mut payload = Vec::new();
        scheduling_request
            .encode(&mut payload)
            .map_err(|e| internal_failure("encode scheduling request", &e))?;

        let channel_msg = Message {
            id: ulid::Ulid::new().to_string(),
            sender_id: String::new(),
            receiver_id: String::new(),
            channel: "scheduling:requests".to_string(),
            message_type: "scheduling_request".to_string(),
            payload,
            timestamp: Some(prost_types::Timestamp::from(SystemTime::now())),
            headers: HashMap::new(),
            priority: 50, // Normal priority
            ttl: None,
            delivery_count: 0,
            idempotency_key: String::new(),
            conflict_resolution: 0,
            correlation_id: String::new(),
            reply_to: String::new(),
            partition_key: String::new(),
            uri_path: String::new(),
            uri_method: String::new(),
        };

        self.request_channel
            .publish(channel_msg)
            .await
            .map_err(|e| internal_failure("publish scheduling request", &e))?;
        Ok(())
    }
}

#[tonic::async_trait]
impl SchedulingService for SchedulingServiceImpl {
    async fn schedule_actor(
        &self,
        request: Request<ScheduleActorRequest>,
    ) -> Result<Response<ScheduleActorResponse>, Status> {
        // Tenant and namespace come from the auth layer's verified headers; the request itself
        // carries neither. Authorized FIRST, before the body is validated or anything is stored
        // or published, so an unauthorized caller learns nothing about what a valid request is.
        let ctx = Self::caller_context(&request)?;
        let req = request.into_inner();

        if req.requirements.is_none() {
            return Err(Status::invalid_argument("requirements is required"));
        }

        // Generate request ID if not provided
        let request_id = if req.request_id.is_empty() {
            ulid::Ulid::new().to_string()
        } else {
            req.request_id
        };

        // Create scheduling request
        let scheduling_request = SchedulingRequest {
            request_id: request_id.clone(),
            requirements: req.requirements,
            namespace: ctx.namespace().to_string(),
            tenant_id: ctx.tenant_id().to_string(),
            status: SchedulingStatus::SchedulingStatusPending as i32,
            selected_node_id: String::new(),
            actor_id: String::new(),
            error_message: String::new(),
            created_at: Some(prost_types::Timestamp::from(SystemTime::now())),
            ..Default::default()
        };

        // Store request in state store (PENDING)
        self.state_store
            .store_request(&ctx, scheduling_request.clone())
            .await
            .map_err(|e| match e {
                // The id is unique per tenant and namespace; the answer names the caller's own id
                // only, never backend text, and another tenant's id is never a duplicate.
                SchedulingStoreError::AlreadyExists(message) => Status::already_exists(message),
                other => internal_failure("store scheduling request", &other),
            })?;

        self.publish_request(&scheduling_request).await?;

        // Return immediately with request_id and PENDING status
        Ok(Response::new(ScheduleActorResponse {
            request_id,
            status: SchedulingStatus::SchedulingStatusPending as i32,
            node_id: String::new(),
            node_address: String::new(),
            error_message: String::new(),
            timestamp: Some(prost_types::Timestamp::from(SystemTime::now())),
        }))
    }

    async fn get_scheduling_status(
        &self,
        request: Request<GetSchedulingStatusRequest>,
    ) -> Result<Response<GetSchedulingStatusResponse>, Status> {
        // Tenant and namespace from the verified gRPC metadata (set by the auth layer), with the
        // caller's grant, so the state store is read in a context that stays restricted.
        let ctx = Self::caller_context(&request)?;
        let req = request.into_inner();

        // Query state store for request (with tenant/namespace isolation)
        let scheduling_request = self
            .state_store
            .get_request(&ctx, &req.request_id)
            .await
            .map_err(|e| internal_failure("read scheduling request", &e))?
            .ok_or_else(|| {
                Status::not_found(format!("Scheduling request {} not found", req.request_id))
            })?;

        Ok(Response::new(GetSchedulingStatusResponse {
            request_id: req.request_id.clone(),
            request: Some(scheduling_request),
        }))
    }

    async fn get_node_capacity(
        &self,
        request: Request<GetNodeCapacityRequest>,
    ) -> Result<Response<GetNodeCapacityResponse>, Status> {
        let ctx = self.infrastructure_context(&request)?;
        let req = request.into_inner();

        // Query capacity tracker for node capacity
        let capacity = self
            .capacity_tracker
            .get_node_capacity(&ctx, &req.node_id)
            .await
            .map_err(|e| internal_failure("read node capacity", &e))?
            .ok_or_else(|| Status::not_found(format!("Node {} not found", req.node_id)))?;

        Ok(Response::new(GetNodeCapacityResponse {
            request_id: req.request_id.clone(),
            capacity: Some(capacity),
        }))
    }

    async fn list_node_capacities(
        &self,
        request: Request<ListNodeCapacitiesRequest>,
    ) -> Result<Response<ListNodeCapacitiesResponse>, Status> {
        let ctx = self.infrastructure_context(&request)?;
        let req = request.into_inner();

        // Extract filters
        let label_filter = if req.label_filters.is_empty() {
            None
        } else {
            Some(req.label_filters)
        };

        // Query capacity tracker for node capacities (no min_resources filter for now)
        let capacities = self
            .capacity_tracker
            .list_node_capacities(&ctx, label_filter.as_ref(), None)
            .await
            .map_err(|e| internal_failure("list node capacities", &e))?;

        // Convert to NodeCapacityEntry format
        let entries: Vec<NodeCapacityEntry> = capacities
            .into_iter()
            .map(|(node_id, capacity)| NodeCapacityEntry {
                node_id,
                capacity: Some(capacity),
            })
            .collect();

        let (capacities, page) = page_capacities(entries, req.page)?;
        Ok(Response::new(ListNodeCapacitiesResponse {
            request_id: req.request_id.clone(),
            capacities,
            page: Some(page),
        }))
    }
}

/// The requested window of `entries` in node-id order, with its page info. An unset page is
/// the default page, so the answer is bounded however many nodes are registered.
// Decision: the tracker hands back a map, so the order is fixed here (by node id) rather than
// in the tracker: an offset only means something against one stable order.
fn page_capacities(
    mut entries: Vec<NodeCapacityEntry>,
    page: Option<plexspaces_proto::common::v1::PageRequest>,
) -> Result<
    (
        Vec<NodeCapacityEntry>,
        plexspaces_proto::common::v1::PageResponse,
    ),
    Status,
> {
    let page = page.unwrap_or_default();
    let (offset, limit) = plexspaces_common::paging::page_window(page.offset, page.limit)
        .map_err(|e| Status::invalid_argument(e.to_string()))?;
    entries.sort_by(|a, b| a.node_id.cmp(&b.node_id));
    let total = entries.len();
    let window: Vec<NodeCapacityEntry> = entries.into_iter().skip(offset).take(limit).collect();
    let info = plexspaces_proto::common::v1::PageResponse {
        request_id: page.request_id,
        total_size: i32::try_from(total).unwrap_or(i32::MAX),
        total_size_known: true,
        offset: i32::try_from(offset).unwrap_or(i32::MAX),
        limit: i32::try_from(limit).unwrap_or(i32::MAX),
        has_next: offset.saturating_add(window.len()) < total,
    };
    Ok((window, info))
}

#[cfg(test)]
mod paging_tests {
    use super::*;

    fn entries(count: usize) -> Vec<NodeCapacityEntry> {
        // Unsorted on purpose: a page must not depend on the map order of the tracker.
        (0..count)
            .rev()
            .map(|i| NodeCapacityEntry {
                node_id: format!("node-{i:03}"),
                capacity: None,
            })
            .collect()
    }

    fn page(offset: i32, limit: i32) -> Option<plexspaces_proto::common::v1::PageRequest> {
        Some(plexspaces_proto::common::v1::PageRequest {
            offset,
            limit,
            ..Default::default()
        })
    }

    fn ids(entries: &[NodeCapacityEntry]) -> Vec<&str> {
        entries.iter().map(|e| e.node_id.as_str()).collect()
    }

    #[test]
    fn a_page_is_a_window_of_the_node_id_order() {
        let (window, info) = page_capacities(entries(5), page(1, 2)).unwrap();

        assert_eq!(ids(&window), ["node-001", "node-002"]);
        assert_eq!((info.total_size, info.offset, info.limit), (5, 1, 2));
        assert!(info.has_next);
    }

    #[test]
    fn the_last_page_has_no_next() {
        let (window, info) = page_capacities(entries(5), page(4, 2)).unwrap();

        assert_eq!(ids(&window), ["node-004"]);
        assert!(!info.has_next);
    }

    #[test]
    fn no_page_request_serves_the_default_page_size() {
        let count = plexspaces_common::paging::DEFAULT_PAGE_SIZE + 5;
        let (window, info) = page_capacities(entries(count), None).unwrap();

        assert_eq!(window.len(), plexspaces_common::paging::DEFAULT_PAGE_SIZE);
        assert_eq!(info.total_size as usize, count);
        assert!(info.has_next);
    }

    #[test]
    fn an_offset_past_the_end_is_an_empty_page() {
        let (window, info) = page_capacities(entries(3), page(10, 2)).unwrap();

        assert!(window.is_empty());
        assert!(!info.has_next);
    }

    #[test]
    fn a_negative_offset_or_limit_is_invalid_argument() {
        for bad in [page(-1, 2), page(0, -2)] {
            let status = page_capacities(entries(3), bad).unwrap_err();
            assert_eq!(status.code(), tonic::Code::InvalidArgument);
        }
    }
}

#[cfg(all(test, feature = "sqlite-backend"))]
mod tests {
    use super::*;
    use crate::capacity_tracker::CapacityTracker;
    use crate::state_store::sql::SqliteSchedulingStateStore;
    use plexspaces_actor::object_registry::{ObjectRegistryImpl, SqliteObjectRegistryRepository};
    use plexspaces_actor::{AuthLayerApplied, ObjectRegistry};
    use plexspaces_channel::InMemoryChannel;
    use plexspaces_proto::{
        actor::v1::ActorResourceRequirements, channel::v1::ChannelConfig, common::v1::ResourceSpec,
    };
    use std::sync::Arc;

    async fn create_test_service() -> (
        SchedulingServiceImpl,
        Arc<SqliteSchedulingStateStore>,
        Arc<InMemoryChannel>,
    ) {
        let state_store = Arc::new(
            SqliteSchedulingStateStore::new(":memory:", Arc::new(plexspaces_common::SystemClock))
                .await
                .unwrap(),
        );
        let repo = Arc::new(
            SqliteObjectRegistryRepository::new(
                ":memory:",
                Arc::new(plexspaces_common::SystemClock),
            )
            .await
            .unwrap(),
        );
        let registry: Arc<dyn ObjectRegistry> = Arc::new(ObjectRegistryImpl::new(repo));
        let capacity_tracker = Arc::new(CapacityTracker::new(registry));

        let channel_config = ChannelConfig {
            name: "scheduling:requests".to_string(),
            provider: plexspaces_proto::channel::v1::ChannelProvider::ChannelProviderInMemory
                as i32,
            capacity: 100,
            delivery: plexspaces_proto::channel::v1::DeliveryGuarantee::DeliveryGuaranteeAtLeastOnce
                as i32,
            ordering: plexspaces_proto::channel::v1::OrderingGuarantee::OrderingGuaranteeFifo
                as i32,
            ..Default::default()
        };
        let channel = Arc::new(
            futures::executor::block_on(InMemoryChannel::new(
                &plexspaces_channel::ChannelScope::new("test-tenant", "test-ns"),
                channel_config,
            ))
            .unwrap(),
        );

        let service =
            SchedulingServiceImpl::new(state_store.clone(), channel.clone(), capacity_tracker);

        (service, state_store, channel)
    }

    /// What the auth layer stamps for a wildcard token: the grant and the marker that the layer
    /// ran on a node that authenticates.
    fn grant_everything<T>(request: &mut Request<T>) {
        request
            .metadata_mut()
            .insert("x-allowed-namespaces", "*".parse().unwrap());
        request.extensions_mut().insert(AuthLayerApplied::new(true));
    }

    #[tokio::test]
    async fn test_schedule_actor() {
        let (service, state_store, _) = create_test_service().await;

        let req = ScheduleActorRequest {
            requirements: Some(ActorResourceRequirements {
                placement: Some(plexspaces_proto::actor::v1::NodePlacement {
                    strategy: plexspaces_proto::actor::v1::NodePlacementStrategy::NodePlacementStrategyUnspecified as i32,
                    cluster: String::new(),
                    node_ids: vec![],
                    required_labels: HashMap::new(),
                    avoid_node_ids: vec![],
                    resource_requirements: Some(ResourceSpec {
                        cpu_cores: 1.0,
                        memory_bytes: 512 * 1024 * 1024,
                        disk_bytes: 0,
                        gpu_count: 0,
                        gpu_type: String::new(),
                    }),
                    affinity_labels: HashMap::new(),
                }),
            }),
            request_id: ulid::Ulid::new().to_string(),
        };

        // Create request with metadata for tenant/namespace
        let mut request = Request::new(req);
        request
            .metadata_mut()
            .insert("x-tenant-id", "test-tenant".parse().unwrap());
        request
            .metadata_mut()
            .insert("x-namespace", "default".parse().unwrap());
        grant_everything(&mut request);

        let response = service.schedule_actor(request).await.unwrap().into_inner();

        assert_eq!(
            response.status,
            SchedulingStatus::SchedulingStatusPending as i32
        );
        assert!(!response.request_id.is_empty());

        // Verify request was stored using the same tenant/namespace it was created with
        let ctx =
            RequestContext::new_without_auth("test-tenant".to_string(), "default".to_string());
        let stored = state_store
            .get_request(&ctx, &response.request_id)
            .await
            .unwrap();
        assert!(stored.is_some());
        assert_eq!(
            stored.unwrap().status,
            SchedulingStatus::SchedulingStatusPending as i32
        );
    }

    #[tokio::test]
    async fn test_schedule_actor_missing_requirements() {
        let (service, _, _) = create_test_service().await;

        let req = ScheduleActorRequest {
            requirements: None,
            request_id: ulid::Ulid::new().to_string(),
        };

        // Authorized first: only a caller that may schedule learns what a valid body is.
        let wildcard = &CALLERS[1];
        let result = service.schedule_actor(sent_by(wildcard, OWN, req)).await;
        assert_eq!(result.unwrap_err().code(), tonic::Code::InvalidArgument);
    }

    #[tokio::test]
    async fn a_refused_caller_is_denied_before_the_body_is_validated() {
        let (service, _, _) = create_test_service().await;
        let req = ScheduleActorRequest {
            requirements: None,
            request_id: String::new(),
        };

        let result = service
            .schedule_actor(sent_by(&CALLERS[0], OTHER, req))
            .await;

        assert_eq!(result.unwrap_err().code(), tonic::Code::PermissionDenied);
    }

    /// A SCHEDULED request `request_id` of tenant `test-tenant`, namespace `test-ns`.
    fn scheduled_request(request_id: &str) -> SchedulingRequest {
        SchedulingRequest {
            request_id: request_id.to_string(),
            requirements: Some(ActorResourceRequirements {
                placement: Some(plexspaces_proto::actor::v1::NodePlacement {
                    strategy: plexspaces_proto::actor::v1::NodePlacementStrategy::NodePlacementStrategyUnspecified as i32,
                    cluster: String::new(),
                    node_ids: vec![],
                    required_labels: HashMap::new(),
                    avoid_node_ids: vec![],
                    resource_requirements: Some(ResourceSpec {
                        cpu_cores: 1.0,
                        memory_bytes: 512 * 1024 * 1024,
                        disk_bytes: 0,
                        gpu_count: 0,
                        gpu_type: String::new(),
                    }),
                    affinity_labels: HashMap::new(),
                }),
            }),
            namespace: "test-ns".to_string(),
            tenant_id: "test-tenant".to_string(),
            status: SchedulingStatus::SchedulingStatusScheduled as i32,
            selected_node_id: "node-1".to_string(),
            actor_id: "actor-1".to_string(),
            error_message: String::new(),
            created_at: Some(prost_types::Timestamp::from(SystemTime::now())),
            scheduled_at: Some(prost_types::Timestamp::from(SystemTime::now())),
            completed_at: Some(prost_types::Timestamp::from(SystemTime::now())),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn test_get_scheduling_status() {
        let (service, state_store, _) = create_test_service().await;

        let request_id = "test-request-1".to_string();
        let ctx =
            RequestContext::new_without_auth("test-tenant".to_string(), "test-ns".to_string());
        state_store
            .store_request(&ctx, scheduled_request(&request_id))
            .await
            .unwrap();

        let req = GetSchedulingStatusRequest {
            request_id: request_id.clone(),
        };
        let mut request = Request::new(req);
        request
            .metadata_mut()
            .insert("x-tenant-id", "test-tenant".parse().unwrap());
        request
            .metadata_mut()
            .insert("x-namespace", "test-ns".parse().unwrap());
        grant_everything(&mut request);
        let response = service
            .get_scheduling_status(request)
            .await
            .unwrap()
            .into_inner();

        assert!(response.request.is_some());
        let returned_request = response.request.unwrap();
        assert_eq!(returned_request.request_id, request_id);
        assert_eq!(
            returned_request.status,
            SchedulingStatus::SchedulingStatusScheduled as i32
        );
        assert_eq!(returned_request.selected_node_id, "node-1");
    }

    #[tokio::test]
    async fn test_get_scheduling_status_not_found() {
        let (service, _, _) = create_test_service().await;

        let req = GetSchedulingStatusRequest {
            request_id: "non-existent".to_string(),
        };
        let mut request = Request::new(req);
        request
            .metadata_mut()
            .insert("x-tenant-id", "test-tenant".parse().unwrap());
        request
            .metadata_mut()
            .insert("x-namespace", "test-ns".parse().unwrap());
        grant_everything(&mut request);
        let result = service.get_scheduling_status(request).await;
        assert_eq!(result.unwrap_err().code(), tonic::Code::NotFound);
    }

    fn capacity_get(node_id: &str) -> Request<GetNodeCapacityRequest> {
        Request::new(GetNodeCapacityRequest {
            request_id: ulid::Ulid::new().to_string(),
            node_id: node_id.to_string(),
        })
    }

    fn with_node_call<T>(mut request: Request<T>, kind: NodeCallKind) -> Request<T> {
        request
            .extensions_mut()
            .insert(AuthenticatedNodeCall::new("node:peer", kind));
        request
    }

    #[tokio::test]
    async fn tenants_cannot_read_node_capacities() {
        let (service, _, _) = create_test_service().await;
        let mut list = Request::new(ListNodeCapacitiesRequest::default());
        list.metadata_mut()
            .insert("x-tenant-id", "acme".parse().unwrap());
        let denied = service.list_node_capacities(list).await.unwrap_err();
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);

        let mut get = capacity_get("node-1");
        get.metadata_mut()
            .insert("x-tenant-id", "acme".parse().unwrap());
        let denied = service.get_node_capacity(get).await.unwrap_err();
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);
    }

    #[tokio::test]
    async fn a_request_without_proof_of_a_node_call_is_denied_even_without_a_tenant() {
        let (service, _, _) = create_test_service().await;
        let denied = service
            .list_node_capacities(Request::new(ListNodeCapacitiesRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);
        let denied = service
            .get_node_capacity(capacity_get("node-1"))
            .await
            .unwrap_err();
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);

        // Headers that look like a node call prove nothing; only the layer's extension does.
        let mut forged = Request::new(ListNodeCapacitiesRequest::default());
        forged
            .metadata_mut()
            .insert("x-admin", "true".parse().unwrap());
        forged
            .metadata_mut()
            .insert("x-plexspaces-call-kind", "internal".parse().unwrap());
        let denied = service.list_node_capacities(forged).await.unwrap_err();
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);
    }

    #[tokio::test]
    async fn a_delegated_node_call_is_denied() {
        let (service, _, _) = create_test_service().await;
        let request = with_node_call(
            Request::new(ListNodeCapacitiesRequest::default()),
            NodeCallKind::Delegated,
        );
        let denied = service.list_node_capacities(request).await.unwrap_err();
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);
    }

    #[tokio::test]
    async fn an_internal_node_call_may_read_node_capacities() {
        let (service, _, _) = create_test_service().await;
        let request = with_node_call(
            Request::new(ListNodeCapacitiesRequest::default()),
            NodeCallKind::Internal,
        );
        assert!(service.list_node_capacities(request).await.is_ok());
    }

    #[tokio::test]
    async fn test_get_node_capacity_not_found() {
        let (service, _, _) = create_test_service().await;

        let req = GetNodeCapacityRequest {
            request_id: ulid::Ulid::new().to_string(),
            node_id: "non-existent".to_string(),
        };

        let result = service
            .get_node_capacity(with_node_call(Request::new(req), NodeCallKind::Internal))
            .await;
        assert_eq!(result.unwrap_err().code(), tonic::Code::NotFound);
    }

    // ---- Namespace authorization: callers x header namespace ----

    // The callers, namespaces and denial text are the shared table every service is tested with.
    // The system scope has no metadata form for this service (its infrastructure reads are
    // covered above).
    use plexspaces_actor::namespace_test_callers::{
        denied_message as denied, request_in as sent_by, Case, CALLERS, OTHER, OWN, TENANT,
    };

    fn schedule_with_id(id: &str) -> ScheduleActorRequest {
        ScheduleActorRequest {
            requirements: Some(ActorResourceRequirements::default()),
            request_id: id.to_string(),
        }
    }

    #[tokio::test]
    async fn scheduling_follows_the_callers_grant_and_stores_nothing_when_refused() {
        for caller in CALLERS.iter() {
            for case in Case::ALL {
                let namespace = case.body();
                let (service, state_store, _) = create_test_service().await;
                let id = format!("req-{}-{case:?}", caller.name);

                let result = service
                    .schedule_actor(sent_by(caller, namespace, schedule_with_id(&id)))
                    .await;

                let ctx =
                    RequestContext::new_without_auth(TENANT.to_string(), namespace.to_string());
                let stored = state_store.get_request(&ctx, &id).await.unwrap();
                let label = format!("{} / {namespace:?}", caller.name);
                if caller.is_denied(case) {
                    let status = result.unwrap_err();
                    assert_eq!(status.code(), tonic::Code::PermissionDenied, "{label}");
                    assert_eq!(status.message(), denied(), "{label}");
                    assert!(stored.is_none(), "{label}: a refused request was stored");
                } else {
                    result.unwrap_or_else(|e| panic!("{label}: {e}"));
                    assert!(
                        stored.is_some(),
                        "{label}: a permitted request was not stored"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn a_refused_status_read_cannot_tell_an_existing_request_from_a_missing_one() {
        let (service, state_store, _) = create_test_service().await;
        let other = RequestContext::new_without_auth(TENANT.to_string(), OTHER.to_string());
        state_store
            .store_request(
                &other,
                SchedulingRequest {
                    request_id: "exists".to_string(),
                    requirements: Some(ActorResourceRequirements::default()),
                    namespace: OTHER.to_string(),
                    tenant_id: TENANT.to_string(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let restricted = &CALLERS[0];

        let mut answers = Vec::new();
        for id in ["exists", "missing"] {
            let request = sent_by(
                restricted,
                OTHER,
                GetSchedulingStatusRequest {
                    request_id: id.to_string(),
                },
            );
            let status = service.get_scheduling_status(request).await.unwrap_err();
            answers.push((status.code(), status.message().to_string()));
        }

        assert_eq!(answers[0], answers[1]);
        assert_eq!(answers[0], (tonic::Code::PermissionDenied, denied()));
    }

    #[tokio::test]
    async fn status_reads_follow_the_callers_grant() {
        for caller in CALLERS.iter() {
            for case in Case::ALL {
                let namespace = case.body();
                let (service, state_store, _) = create_test_service().await;
                let ctx =
                    RequestContext::new_without_auth(TENANT.to_string(), namespace.to_string());
                state_store
                    .store_request(
                        &ctx,
                        SchedulingRequest {
                            request_id: "r".to_string(),
                            requirements: Some(ActorResourceRequirements::default()),
                            namespace: namespace.to_string(),
                            tenant_id: TENANT.to_string(),
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();

                let result = service
                    .get_scheduling_status(sent_by(
                        caller,
                        namespace,
                        GetSchedulingStatusRequest {
                            request_id: "r".to_string(),
                        },
                    ))
                    .await;

                let label = format!("{} / {namespace:?}", caller.name);
                if caller.is_denied(case) {
                    let status = result.unwrap_err();
                    assert_eq!(status.code(), tonic::Code::PermissionDenied, "{label}");
                    assert_eq!(status.message(), denied(), "{label}");
                } else {
                    let found = result
                        .unwrap_or_else(|e| panic!("{label}: {e}"))
                        .into_inner();
                    assert!(found.request.is_some(), "{label}");
                }
            }
        }
    }

    /// A wildcard caller of tenant `tenant` scheduling request `id` in namespace `OWN`.
    async fn schedule_as_tenant(
        service: &SchedulingServiceImpl,
        tenant: &str,
        id: &str,
    ) -> Result<Response<ScheduleActorResponse>, Status> {
        let mut request = sent_by(&CALLERS[1], OWN, schedule_with_id(id));
        request
            .metadata_mut()
            .insert("x-tenant-id", tenant.parse().unwrap());
        service.schedule_actor(request).await
    }

    #[tokio::test]
    async fn two_tenants_may_schedule_the_same_request_id() {
        let (service, state_store, _) = create_test_service().await;

        schedule_as_tenant(&service, TENANT, "same-id")
            .await
            .unwrap();
        schedule_as_tenant(&service, "t2", "same-id").await.unwrap();

        for tenant in [TENANT, "t2"] {
            let ctx = RequestContext::new_without_auth(tenant.to_string(), OWN.to_string());
            let stored = state_store
                .get_request(&ctx, "same-id")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(stored.tenant_id, tenant);
        }
    }

    #[tokio::test]
    async fn a_duplicate_request_id_of_the_same_tenant_is_already_exists_without_backend_text() {
        let (service, _, _) = create_test_service().await;
        schedule_as_tenant(&service, TENANT, "dup").await.unwrap();

        let status = schedule_as_tenant(&service, TENANT, "dup")
            .await
            .unwrap_err();

        assert_eq!(status.code(), tonic::Code::AlreadyExists);
        assert_eq!(status.message(), "Request dup already exists");
    }

    #[tokio::test]
    async fn a_request_that_skipped_the_auth_layer_is_unauthenticated_and_stores_nothing() {
        let (service, state_store, _) = create_test_service().await;
        // Every identity header a layer would stamp, but no marker: nobody vouches for them.
        let mut schedule = sent_by(&CALLERS[1], OWN, schedule_with_id("bypass"));
        schedule.extensions_mut().remove::<AuthLayerApplied>();
        let status = service.schedule_actor(schedule).await.unwrap_err();
        assert_eq!(status.code(), tonic::Code::Unauthenticated);

        let ctx = RequestContext::new_without_auth(TENANT.to_string(), OWN.to_string());
        assert!(state_store
            .get_request(&ctx, "bypass")
            .await
            .unwrap()
            .is_none());

        let mut read = sent_by(
            &CALLERS[1],
            OWN,
            GetSchedulingStatusRequest {
                request_id: "bypass".into(),
            },
        );
        read.extensions_mut().remove::<AuthLayerApplied>();
        let status = service.get_scheduling_status(read).await.unwrap_err();
        assert_eq!(status.code(), tonic::Code::Unauthenticated);
    }

    #[tokio::test]
    async fn a_node_without_authentication_marks_requests_and_they_need_no_identity() {
        let (service, state_store, _) = create_test_service().await;
        // The layer of an authentication-off node stamps the marker and no identity at all.
        let mut request = Request::new(schedule_with_id("anonymous"));
        request
            .extensions_mut()
            .insert(AuthLayerApplied::new(false));

        service.schedule_actor(request).await.unwrap();

        let ctx = RequestContext::new_without_auth(
            plexspaces_common::NO_AUTH_TENANT_ID.to_string(),
            String::new(),
        );
        assert!(state_store
            .get_request(&ctx, "anonymous")
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn a_node_with_authentication_refuses_a_marked_request_without_a_tenant() {
        let (service, _, _) = create_test_service().await;
        let mut request = Request::new(schedule_with_id("no-tenant"));
        request.extensions_mut().insert(AuthLayerApplied::new(true));

        let status = service.schedule_actor(request).await.unwrap_err();

        assert_eq!(status.code(), tonic::Code::Unauthenticated);
    }

    #[tokio::test]
    async fn test_list_node_capacities() {
        let (service, _, _) = create_test_service().await;

        let req = ListNodeCapacitiesRequest {
            request_id: ulid::Ulid::new().to_string(),
            label_filters: HashMap::new(),
            page: None,
        };

        let response = service
            .list_node_capacities(with_node_call(Request::new(req), NodeCallKind::Internal))
            .await
            .unwrap()
            .into_inner();

        // Should return empty list (no nodes registered)
        assert_eq!(response.capacities.len(), 0);
    }
}
