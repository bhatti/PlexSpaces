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

//! Tenant isolation: what an authenticated caller may see and which scope reaches the
//! backing services.

use super::support::{
    create_dashboard_service, create_test_node, enable_auth, register_application_with_metadata,
    register_behavior_registry,
};
use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_proto::dashboard::v1::{
    dashboard_service_server::DashboardService, GetActorsRequest, GetApplicationsRequest,
};
use std::sync::Arc;
use tonic::Request;

/// `request` as the authentication layer leaves it for a caller of `tenant` holding `grant` (the
/// value it stamps in `x-allowed-namespaces`): the verified identity and the layer's marker.
fn verified<T>(mut request: Request<T>, tenant: &str, grant: &str) -> Request<T> {
    request
        .extensions_mut()
        .insert(plexspaces_actor::AuthLayerApplied::new(true));
    let metadata = request.metadata_mut();
    metadata.insert("x-tenant-id", tenant.parse().unwrap());
    metadata.insert("x-allowed-namespaces", grant.parse().unwrap());
    request
}

#[tokio::test]
async fn test_get_applications_respects_authenticated_tenant_scope() {
    let (_db, node) = create_test_node("test-node-app-auth").await;
    register_application_with_metadata(node.clone(), "app-a", "1.0.0", "ns-a", "tenant-a")
        .await
        .unwrap();
    register_application_with_metadata(node.clone(), "app-b", "1.0.0", "ns-b", "tenant-b")
        .await
        .unwrap();

    node.service_locator()
        .register_security_config(plexspaces_proto::node::v1::SecurityConfig {
            disable_auth: false,
            oidc: None,
            ..Default::default()
        })
        .await;

    let service = create_dashboard_service(node).await;
    let list = |grant: &str| {
        let mut request = verified(
            Request::new(GetApplicationsRequest {
                request_id: ulid::Ulid::new().to_string(),
                node_id: String::new(),
                tenant_id: String::new(),
                namespace: String::new(),
                name_pattern: String::new(),
                page: None,
            }),
            "tenant-a",
            grant,
        );
        request
            .metadata_mut()
            .insert("x-admin", "false".parse().unwrap());
        request
    };

    let response = service
        .get_applications(list("ns-a"))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.applications.len(), 1);
    assert_eq!(response.applications[0].name, "app-a");
    assert_eq!(response.applications[0].tenant_id, "tenant-a");
    assert_eq!(response.applications[0].namespace, "ns-a", "the registered namespace");

    // A token holding another namespace of the same tenant sees none of its applications.
    let none = service
        .get_applications(list("ns-other"))
        .await
        .unwrap()
        .into_inner();
    assert!(none.applications.is_empty());
}

fn applications_request(tenant_id: &str) -> Request<GetApplicationsRequest> {
    Request::new(GetApplicationsRequest {
        request_id: ulid::Ulid::new().to_string(),
        node_id: String::new(),
        tenant_id: tenant_id.to_string(),
        namespace: String::new(),
        name_pattern: String::new(),
        page: None,
    })
}

#[tokio::test]
async fn test_non_admin_cannot_name_another_tenant() {
    let (_db, node) = create_test_node("test-node-tenant-override").await;
    register_application_with_metadata(node.clone(), "app-a", "1.0.0", "ns-a", "tenant-a")
        .await
        .unwrap();
    register_application_with_metadata(node.clone(), "app-b", "1.0.0", "ns-b", "tenant-b")
        .await
        .unwrap();
    enable_auth(&node).await;
    let service = create_dashboard_service(node).await;

    let mut request = verified(applications_request("tenant-b"), "tenant-a", "*");
    request
        .metadata_mut()
        .insert("x-admin", "false".parse().unwrap());
    let status = service.get_applications(request).await.unwrap_err();
    assert_eq!(status.code(), tonic::Code::PermissionDenied);

    // Naming the verified tenant itself is fine.
    let request = verified(applications_request("tenant-a"), "tenant-a", "*");
    let response = service.get_applications(request).await.unwrap().into_inner();
    assert_eq!(response.applications.len(), 1);
    assert_eq!(response.applications[0].tenant_id, "tenant-a");

    // No verified tenant at all is not a license to see everything.
    let mut anonymous = applications_request("");
    anonymous
        .extensions_mut()
        .insert(plexspaces_actor::AuthLayerApplied::new(true));
    let status = service.get_applications(anonymous).await.unwrap_err();
    assert_eq!(status.code(), tonic::Code::Unauthenticated);

    // A request that never passed the authentication layer carries no marker: refused.
    let mut unmarked = applications_request("");
    unmarked
        .metadata_mut()
        .insert("x-tenant-id", "tenant-a".parse().unwrap());
    let status = service.get_applications(unmarked).await.unwrap_err();
    assert_eq!(status.code(), tonic::Code::Unauthenticated);
}

#[tokio::test]
async fn test_forged_singular_role_header_does_not_grant_admin() {
    let (_db, node) = create_test_node("test-node-forged-role").await;
    register_application_with_metadata(node.clone(), "app-a", "1.0.0", "ns-a", "tenant-a")
        .await
        .unwrap();
    register_application_with_metadata(node.clone(), "app-b", "1.0.0", "ns-b", "tenant-b")
        .await
        .unwrap();
    enable_auth(&node).await;
    let service = create_dashboard_service(node).await;

    let mut request = verified(applications_request(""), "tenant-a", "*");
    request
        .metadata_mut()
        .insert("x-user-role", "admin".parse().unwrap());
    let response = service.get_applications(request).await.unwrap().into_inner();
    assert_eq!(response.applications.len(), 1);
    assert_eq!(response.applications[0].name, "app-a");
}

/// Blob service that records the scope each dashboard call arrived with.
#[derive(Default)]
struct ScopeRecorder {
    scopes: std::sync::Mutex<Vec<(String, String)>>,
}

impl ScopeRecorder {
    fn record(&self, ctx: &RequestContext) {
        self.scopes
            .lock()
            .unwrap()
            .push((ctx.tenant_id().to_string(), ctx.namespace().to_string()));
    }
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[async_trait::async_trait]
impl plexspaces_actor::BlobServiceTrait for ScopeRecorder {
    async fn upload(
        &self,
        _: &RequestContext,
        _: &str,
        _: Vec<u8>,
        _: Option<String>,
        _: std::collections::HashMap<String, String>,
    ) -> Result<String, BoxError> {
        unimplemented!()
    }
    async fn download(&self, _: &RequestContext, _: &str) -> Result<Vec<u8>, BoxError> {
        unimplemented!()
    }
    async fn download_by_name(
        &self,
        _: &RequestContext,
        _: &str,
    ) -> Result<Option<Vec<u8>>, BoxError> {
        unimplemented!()
    }
    async fn delete(&self, _: &RequestContext, _: &str) -> Result<(), BoxError> {
        unimplemented!()
    }
    async fn delete_by_name(&self, _: &RequestContext, _: &str) -> Result<bool, BoxError> {
        unimplemented!()
    }
    async fn exists(&self, _: &RequestContext, _: &str) -> Result<bool, BoxError> {
        unimplemented!()
    }
    async fn list(&self, _: &RequestContext, _: &str, _: usize) -> Result<Vec<String>, BoxError> {
        unimplemented!()
    }
    async fn list_metadata(
        &self,
        ctx: &RequestContext,
        _: &str,
        _: Option<&str>,
        _: usize,
        _: usize,
    ) -> Result<(Vec<plexspaces_proto::storage::v1::BlobMetadata>, bool), BoxError> {
        self.record(ctx);
        Ok((vec![], false))
    }
    async fn generate_presigned_url(
        &self,
        ctx: &RequestContext,
        _: &str,
        _: &str,
        _: std::time::Duration,
    ) -> Result<Option<String>, BoxError> {
        self.record(ctx);
        Ok(None)
    }
    fn as_any(self: Arc<Self>) -> Arc<dyn std::any::Any + Send + Sync> {
        self
    }
}

#[tokio::test]
async fn test_dashboard_blobs_use_the_verified_tenant_and_current_namespace() {
    use plexspaces_proto::dashboard::v1::{GetBlobPresignedUrlRequest, GetBlobsRequest};

    use plexspaces_actor::InitializableServiceLocator;

    let (_db, node) = create_test_node("test-node-blob-scope").await;
    let recorder = Arc::new(ScopeRecorder::default());
    node.service_locator()
        .register_blob_service(recorder.clone())
        .await;
    enable_auth(&node).await;
    let service = create_dashboard_service(node).await;

    let with_scope = |request: Request<GetBlobsRequest>| {
        let mut request = verified(request, "tenant-a", "ns-a");
        request
            .metadata_mut()
            .insert("x-namespace", "ns-a".parse().unwrap());
        request
            .metadata_mut()
            .insert("x-admin", "true".parse().unwrap());
        request
    };
    service
        .get_blobs(with_scope(Request::new(GetBlobsRequest::default())))
        .await
        .unwrap();
    let mut presign = verified(
        Request::new(GetBlobPresignedUrlRequest {
            blob_id: "blob-1".to_string(),
            ..Default::default()
        }),
        "tenant-a",
        "ns-a",
    );
    presign
        .metadata_mut()
        .insert("x-namespace", "ns-a".parse().unwrap());
    service.get_blob_presigned_url(presign).await.unwrap();

    let scopes = recorder.scopes.lock().unwrap().clone();
    let expected = ("tenant-a".to_string(), "ns-a".to_string());
    assert_eq!(scopes, vec![expected.clone(), expected]);

    // A restricted token that names no namespace, or one it does not hold, reaches no blob
    // service call at all.
    for namespace in [None, Some("ns-b")] {
        let mut request = verified(Request::new(GetBlobsRequest::default()), "tenant-a", "ns-a");
        if let Some(namespace) = namespace {
            request
                .metadata_mut()
                .insert("x-namespace", namespace.parse().unwrap());
        }
        let status = service.get_blobs(request).await.unwrap_err();
        assert_eq!(status.code(), tonic::Code::PermissionDenied, "{namespace:?}");
    }
    assert_eq!(recorder.scopes.lock().unwrap().len(), 2, "nothing was read for the refused calls");
}

#[tokio::test]
async fn test_get_actors_respects_authenticated_tenant_scope() {
    use plexspaces_actor::ActorId;

    let (_db, node) = create_test_node("test-node-actors-auth").await;
    register_behavior_registry(node.as_ref(), &["worker"]).await;

    let ctx_a = RequestContext::new_without_auth("tenant-a".to_string(), "ns-a".to_string());
    let ctx_b = RequestContext::new_without_auth("tenant-b".to_string(), "ns-b".to_string());
    let actor_a = ActorId::new("actor-a", "worker", "ns-a", node.id().as_str()).unwrap();
    let actor_b = ActorId::new("actor-b", "worker", "ns-b", node.id().as_str()).unwrap();
    node.spawn(
        &ctx_a,
        &actor_a,
        "worker",
        vec![],
        None,
        std::collections::HashMap::new(),
        vec![],
    )
    .await
    .unwrap();
    node.spawn(
        &ctx_b,
        &actor_b,
        "worker",
        vec![],
        None,
        std::collections::HashMap::new(),
        vec![],
    )
    .await
    .unwrap();

    node.service_locator()
        .register_security_config(plexspaces_proto::node::v1::SecurityConfig {
            disable_auth: false,
            oidc: None,
            ..Default::default()
        })
        .await;

    let service = create_dashboard_service(node).await;
    let response = service
        .get_actors(actors_list("", "ns-a"))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.actors.len(), 1);
    assert_eq!(response.actors[0].tenant_id, "tenant-a");
    assert_eq!(response.actors[0].namespace, "ns-a");

    // A token that does not hold the namespace sees no actor of it, and naming it is refused.
    let none = service
        .get_actors(actors_list("", "ns-other"))
        .await
        .unwrap()
        .into_inner();
    assert!(none.actors.is_empty());
    let status = service
        .get_actors(actors_list("ns-a", "ns-other"))
        .await
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::PermissionDenied);
}

/// A `GetActors` request of `tenant-a` naming `namespace` ("" = none), holding `grant`.
fn actors_list(namespace: &str, grant: &str) -> Request<GetActorsRequest> {
    let mut request = verified(
        Request::new(GetActorsRequest {
            request_id: ulid::Ulid::new().to_string(),
            node_id: String::new(),
            tenant_id: String::new(),
            namespace: namespace.to_string(),
            actor_id_pattern: String::new(),
            actor_group: String::new(),
            actor_type: String::new(),
            status: String::new(),
            since: None,
            page: None,
            behavior_kind: String::new(),
        }),
        "tenant-a",
        grant,
    );
    request
        .metadata_mut()
        .insert("x-admin", "false".parse().unwrap());
    request
}

/// The status of `POST .../actor/{actor_id}/stop` through the dashboard router for a caller of
/// `tenant-a` holding `grant` (the value the auth middleware stamps in `x-allowed-namespaces`).
async fn dashboard_stop_status(
    node: &Arc<plexspaces_node::Node>,
    encoded_actor_id: &str,
    grant: &str,
) -> axum::http::StatusCode {
    use plexspaces_services::actor_service::ActorServiceImpl;
    use tower::ServiceExt;

    let locator = node.service_locator();
    let actor_service = Arc::new(ActorServiceImpl::new(locator.clone(), "stop-node".to_string()));
    let service_locator: Arc<dyn plexspaces_actor::ServiceLocator> = locator;
    let dashboard_service = Arc::new(create_dashboard_service(node.clone()).await);
    let router = plexspaces_dashboard::create_dashboard_router().with_state((
        actor_service,
        false,
        None,
        service_locator,
        Some(dashboard_service),
        None,
    ));
    let request = axum::http::Request::builder()
        .method("POST")
        .uri(format!("/api/v1/dashboard/actor/{encoded_actor_id}/stop"))
        .header("x-tenant-id", "tenant-a")
        .header("x-allowed-namespaces", grant)
        .body(axum::body::Body::empty())
        .unwrap();
    router.oneshot(request).await.unwrap().status()
}

#[tokio::test]
async fn a_token_cannot_stop_an_actor_of_a_namespace_it_does_not_hold() {
    let (_db, node) = create_test_node("test-node-stop-attack").await;
    enable_auth(&node).await;

    // `worker//counter::ns-b@stop-node` percent-encoded, as a browser sends it.
    let victim = "worker%2F%2Fcounter::ns-b@stop-node";
    // A token holding only ns-a is refused before the factory is reached.
    assert_eq!(
        dashboard_stop_status(&node, victim, "ns-a").await,
        axum::http::StatusCode::FORBIDDEN
    );
    // No claim at all is refused the same way.
    assert_eq!(
        dashboard_stop_status(&node, victim, "").await,
        axum::http::StatusCode::FORBIDDEN
    );
    // A token holding ns-b is not refused for its namespace: the stop proceeds to the factory,
    // which has no such actor, so the answer is the factory's failure (a 500 with the cause in
    // the log) and not the denial.
    assert_eq!(
        dashboard_stop_status(&node, victim, "ns-b").await,
        axum::http::StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(
        dashboard_stop_status(&node, victim, "*").await,
        axum::http::StatusCode::INTERNAL_SERVER_ERROR
    );
}
