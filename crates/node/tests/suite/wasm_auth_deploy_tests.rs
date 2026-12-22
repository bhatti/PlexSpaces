// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// A REAL WASM component deployed to a started node with authentication ON: the deploy works
// for a tenant admin over HTTP, the app answers over gRPC, and no other tenant, member or
// anonymous caller can deploy, see, ask or undeploy it. The node, key and tokens come from
// `grpc_auth_startup_tests` (`auth_node`, `start`, `tenant_token`). A real component (13-49 MB)
// deploys over the HTTP upload and over the gRPC deploy methods, whose size limit is per method.

use plexspaces_proto::actor::v1::{actor_service_client::ActorServiceClient, AskReplyRequest};
use plexspaces_proto::application::v1::{
    application_deploy_service_client::ApplicationDeployServiceClient,
    application_service_client::ApplicationServiceClient, ApplicationInfo, ApplicationStatus,
    DeployApplicationRequest, ListApplicationsRequest, UndeployApplicationRequest,
};
use reqwest::StatusCode;
use serial_test::serial;
use tonic::transport::Channel;

use super::grpc_auth_startup_tests::{
    auth_node, auth_node_with, start, tenant_token, with_token, AuthNode,
};
use super::test_helpers::RunningNode;

/// The fixture's own `app-config.toml` (PingActor and EchoActor children) next to the module.
fn dispatch_app_zip() -> Vec<u8> {
    let wasm = plexspaces_test_utils::fixtures::dispatch_test_wasm_bytes();
    let config_path = plexspaces_test_utils::fixtures::dispatch_test_wasm_path()
        .with_file_name("app-config.toml");
    let config = std::fs::read(&config_path).expect("the committed fixture config");
    super::wasm_application_spec_integration_tests::zip_of(&[
        ("app.wasm", wasm),
        ("app-config.toml", config.as_slice()),
    ])
}

const APP: &str = "dispatch-auth";

/// A started auth-ON node with gRPC clients and the callers of the tests below.
struct Fixture {
    auth: AuthNode,
    _running: RunningNode,
    applications: ApplicationServiceClient<Channel>,
    deployments: ApplicationDeployServiceClient<Channel>,
    actors: ActorServiceClient<Channel>,
    admin_a: String,
    member_a: String,
    admin_b: String,
}

async fn fixture(name: &str) -> Fixture {
    fixture_on(auth_node(name, true, true).await).await
}

async fn fixture_on(auth: AuthNode) -> Fixture {
    let running = start(&auth)
        .await
        .expect("a node with a key and the opt-in starts");
    let channel = Channel::from_shared(format!("http://127.0.0.1:{}", auth.port))
        .unwrap()
        .connect()
        .await
        .unwrap();
    Fixture {
        applications: ApplicationServiceClient::new(channel.clone()),
        deployments: ApplicationDeployServiceClient::new(channel.clone()),
        actors: ActorServiceClient::new(channel),
        admin_a: tenant_token(&auth.key, "tenant-a", true, &["*"]),
        member_a: tenant_token(&auth.key, "tenant-a", false, &["*"]),
        admin_b: tenant_token(&auth.key, "tenant-b", true, &["*"]),
        _running: running,
        auth,
    }
}

/// A gRPC deploy request that the auth layer must refuse before it reads the module.
fn deploy_request() -> DeployApplicationRequest {
    DeployApplicationRequest {
        request_id: ulid::Ulid::new().to_string(),
        application_id: APP.to_string(),
        version: "1.0.0".to_string(),
        ..Default::default()
    }
}

async fn deploy_as(f: &Fixture, token: &str) {
    let response = deploy_over_http(f, Some(token)).await;
    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn ping(f: &Fixture, token: &str) -> Result<serde_json::Value, tonic::Status> {
    let reply = f
        .actors
        .clone()
        .ask_reply(with_token(ask_ping(), token, APP))
        .await?
        .into_inner();
    assert!(reply.success, "{}", reply.error_message);
    Ok(serde_json::from_slice(&reply.payload).unwrap())
}

fn ask_ping() -> AskReplyRequest {
    AskReplyRequest {
        request_id: ulid::Ulid::new().to_string(),
        actor_type: "PingActor:ping".to_string(),
        namespace: APP.to_string(),
        http_method: "POST".to_string(),
        payload: serde_json::to_vec(&serde_json::json!({ "op": "ping" })).unwrap(),
        path: format!("/api/v1/actors/{APP}/PingActor/ask"),
        message_type: "call".to_string(),
        ..Default::default()
    }
}

async fn applications_of(f: &Fixture, token: &str) -> Vec<ApplicationInfo> {
    let mut client = f.applications.clone();
    client
        .list_applications(with_token(ListApplicationsRequest::default(), token, ""))
        .await
        .expect("a member lists its tenant's applications")
        .into_inner()
        .applications
}

async fn deploy_over_http(f: &Fixture, token: Option<&str>) -> reqwest::Response {
    deploy_app_over_http(f, token, APP).await
}

/// A deploy whose body is a few bytes: for requests that must be refused before the body is
/// read. The server may close the connection after answering without reading a large body, and
/// a client still writing it can then see a reset instead of the 401.
async fn refused_deploy_over_http(f: &Fixture, token: Option<&str>) -> reqwest::Response {
    send_deploy(f, token, APP, b"refused-before-read".to_vec()).await
}

async fn deploy_app_over_http(f: &Fixture, token: Option<&str>, app_id: &str) -> reqwest::Response {
    send_deploy(f, token, app_id, dispatch_app_zip()).await
}

async fn send_deploy(
    f: &Fixture,
    token: Option<&str>,
    app_id: &str,
    app_file: Vec<u8>,
) -> reqwest::Response {
    let form = reqwest::multipart::Form::new()
        .text("application_id", app_id.to_string())
        .text("name", app_id.to_string())
        .text("version", "1.0.0")
        .part(
            "app_file",
            reqwest::multipart::Part::bytes(app_file)
                .file_name("app.zip")
                .mime_str("application/zip")
                .unwrap(),
        );
    let request = reqwest::Client::new()
        .post(format!(
            "http://127.0.0.1:{}/api/v1/applications/deploy",
            f.auth.port
        ))
        .multipart(form);
    match token {
        Some(token) => request.bearer_auth(token),
        None => request,
    }
    .send()
    .await
    .unwrap()
}

#[tokio::test]
#[serial]
async fn a_tenant_admin_deploys_the_real_component_over_http_and_it_runs_in_that_tenant() {
    let f = fixture("auth-deploy-http").await;

    let response = deploy_over_http(&f, Some(&f.admin_a)).await;

    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["success"], true, "{body}");
    assert_eq!(json["application_id"], APP);
    let listed = applications_of(&f, &f.member_a).await;
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].name, APP);
    assert_eq!(listed[0].tenant_id, "tenant-a");
    assert_eq!(
        listed[0].status,
        ApplicationStatus::ApplicationStatusRunning as i32
    );
}

/// The tenant's actor cap holds for a real deploy under auth: the fixture's two children fill a
/// cap of 2, a second application of the same tenant is refused, another tenant is unaffected.
#[tokio::test]
#[serial]
async fn a_tenants_actor_cap_refuses_a_second_real_deployment_and_leaves_other_tenants_alone() {
    let release = plexspaces_proto::node::v1::ReleaseSpec {
        node: Some(plexspaces_proto::node::v1::NodeConfig {
            actor_quota: Some(plexspaces_proto::node::v1::ActorQuota {
                default_max_actors: 2,
                tenant_overrides: Default::default(),
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let f = fixture_on(auth_node_with("auth-deploy-cap", true, true, Some(release)).await).await;
    deploy_as(&f, &f.admin_a).await;

    let second = deploy_app_over_http(&f, Some(&f.admin_a), "dispatch-auth-second").await;
    assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(
        second
            .text()
            .await
            .unwrap()
            .contains("the actor limit of the tenant is reached"),
        "the refusal says why, with the fixed text"
    );
    let other_tenant = deploy_app_over_http(&f, Some(&f.admin_b), "dispatch-auth-b").await;
    assert_eq!(
        other_tenant.status(),
        StatusCode::OK,
        "tenant B has its own cap"
    );
    let listed: Vec<_> = applications_of(&f, &f.member_a)
        .await
        .into_iter()
        .map(|app| (app.name, app.status))
        .collect();
    assert_eq!(
        listed,
        [
            (
                APP.to_string(),
                ApplicationStatus::ApplicationStatusRunning as i32
            ),
            (
                "dispatch-auth-second".to_string(),
                ApplicationStatus::ApplicationStatusFailed as i32
            ),
        ],
        "the refused application is recorded as failed, the first keeps running"
    );
}

/// Only the module-carrying methods take a big message: a member's `ListApplications`, on the same
/// service, is refused above the standard 5 MiB before its body is buffered.
#[tokio::test]
#[serial]
async fn a_member_call_on_the_deploy_service_is_limited_to_the_standard_message_size() {
    let f = fixture("auth-deploy-member-size").await;
    let oversized = ListApplicationsRequest {
        request_id: "x".repeat(6 * 1024 * 1024),
        ..Default::default()
    };

    let refused = f
        .applications
        .clone()
        .list_applications(with_token(oversized, &f.member_a, ""))
        .await
        .expect_err("a 6 MiB member request is refused");

    assert_eq!(
        refused.code(),
        tonic::Code::ResourceExhausted,
        "{refused:?}"
    );
}

/// A service with no module method stays at 5 MiB for everyone: the auth layer refuses the
/// message from its length prefix, before the payload is read.
#[tokio::test]
#[serial]
async fn a_service_without_module_methods_refuses_a_request_over_5_mib() {
    let f = fixture("auth-deploy-actor-size").await;
    let mut oversized = ask_ping();
    oversized.payload = vec![b'x'; 6 * 1024 * 1024];

    let refused = f
        .actors
        .clone()
        .ask_reply(with_token(oversized, &f.admin_a, APP))
        .await
        .expect_err("a 6 MiB request is refused even for a tenant admin");

    assert_eq!(
        refused.code(),
        tonic::Code::ResourceExhausted,
        "{refused:?}"
    );
}

/// The deploy RPC takes a module of real size (the fixture is tens of MB, far over the 5 MiB
/// limit of every other service) once auth admits a tenant admin.
#[tokio::test]
#[serial]
async fn a_tenant_admin_deploys_the_real_component_over_grpc() {
    use plexspaces_proto::wasm::v1::WasmModule;
    let f = fixture("auth-deploy-grpc").await;
    let module = plexspaces_test_utils::fixtures::dispatch_test_wasm_bytes();
    let request = DeployApplicationRequest {
        wasm_module: Some(WasmModule {
            name: APP.to_string(),
            version: "1.0.0".to_string(),
            module_bytes: module.to_vec(),
            ..Default::default()
        }),
        ..deploy_request()
    };

    let response = f
        .deployments
        .clone()
        .deploy_application(with_token(request, &f.admin_a, ""))
        .await
        .expect("the deploy RPC accepts a module of real size")
        .into_inner();

    assert!(response.success, "{:?}", response.error);
    let listed = applications_of(&f, &f.member_a).await;
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].tenant_id, "tenant-a");
}

#[tokio::test]
#[serial]
async fn the_deployed_component_answers_over_grpc_and_counts_its_pings() {
    let f = fixture("auth-deploy-ask").await;
    deploy_as(&f, &f.admin_a).await;

    for expected in [1, 2] {
        let reply = ping(&f, &f.admin_a)
            .await
            .expect("the deployed actor answers");
        assert_eq!(
            reply,
            serde_json::json!({ "pong": true, "count": expected })
        );
    }
}

#[tokio::test]
#[serial]
async fn another_tenant_cannot_see_ask_or_undeploy_the_application() {
    let f = fixture("auth-deploy-isolation").await;
    let mut applications = f.applications.clone();
    deploy_as(&f, &f.admin_a).await;

    assert_eq!(
        applications_of(&f, &f.admin_b).await.len(),
        0,
        "tenant B lists nothing"
    );
    let asked = ping(&f, &f.admin_b).await;
    assert_eq!(asked.unwrap_err().code(), tonic::Code::NotFound);
    let over_http = reqwest::Client::new()
        .delete(format!(
            "http://127.0.0.1:{}/api/v1/applications/{APP}",
            f.auth.port
        ))
        .bearer_auth(&f.admin_b)
        .send()
        .await
        .unwrap();
    assert_eq!(over_http.status(), StatusCode::NOT_FOUND);
    let undeployed = applications
        .undeploy_application(with_token(
            UndeployApplicationRequest {
                request_id: ulid::Ulid::new().to_string(),
                application_id: APP.to_string(),
                timeout: None,
            },
            &f.admin_b,
            "",
        ))
        .await;
    assert_eq!(undeployed.unwrap_err().code(), tonic::Code::NotFound);
    let still = applications_of(&f, &f.admin_a).await;
    assert_eq!(still.len(), 1, "{still:?}");
    assert_eq!(
        still[0].status,
        ApplicationStatus::ApplicationStatusRunning as i32
    );
    let reply = ping(&f, &f.admin_a)
        .await
        .expect("the owner's app still answers");
    assert_eq!(
        reply,
        serde_json::json!({ "pong": true, "count": 1 }),
        "B's ask never ran"
    );
}

#[tokio::test]
#[serial]
async fn without_a_valid_token_a_deploy_is_unauthenticated() {
    let f = fixture("auth-deploy-anonymous").await;
    let mut deployments = f.deployments.clone();

    let anonymous = deployments
        .deploy_application(tonic::Request::new(deploy_request()))
        .await;
    assert_eq!(anonymous.unwrap_err().code(), tonic::Code::Unauthenticated);
    let garbage = deployments
        .deploy_application(with_token(deploy_request(), "not-a-jwt", APP))
        .await;
    assert_eq!(garbage.unwrap_err().code(), tonic::Code::Unauthenticated);

    assert_eq!(
        refused_deploy_over_http(&f, None).await.status(),
        StatusCode::UNAUTHORIZED
    );
    let invalid = refused_deploy_over_http(&f, Some("not-a-jwt")).await;
    assert_eq!(invalid.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        applications_of(&f, &f.admin_a).await.len(),
        0,
        "nothing was deployed"
    );
}

#[tokio::test]
#[serial]
async fn a_member_who_is_not_an_admin_cannot_deploy() {
    let f = fixture("auth-deploy-member").await;
    let mut deployments = f.deployments.clone();

    let over_grpc = deployments
        .deploy_application(with_token(deploy_request(), &f.member_a, APP))
        .await;
    assert_eq!(over_grpc.unwrap_err().code(), tonic::Code::PermissionDenied);
    assert_eq!(
        deploy_over_http(&f, Some(&f.member_a)).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        applications_of(&f, &f.member_a).await.len(),
        0,
        "nothing was deployed"
    );
}
