// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Two nodes with authentication ON: node1 reaches node2's gRPC services through the pooled
// connection manager (which adds the node token) and node2 serves them behind the production
// gRPC auth layer.

use std::sync::Arc;

use plexspaces_actor::{
    apply_request_context_to_grpc_metadata, internal_request, GrpcRemoteActorStates, NodeCallKind,
    RemoteActorStates, RequestContext, RequestContextExt, ServiceLocator,
};
use plexspaces_channel::mailbox::{Mailbox, MailboxConfig};
use plexspaces_grpc_middleware::{GrpcHttpServerBuilder, JwtKeyPair, NodeTokenMinter};
use plexspaces_node::grpc_auth::{guard_grpc_routes, GrpcAuthState};
use plexspaces_node::NodeBuilder;
use plexspaces_proto::actor::v1::actor_service_server::ActorServiceServer;
use plexspaces_proto::actor::v1::{ActorState, DeleteActorRequest, LinkActorRequest};
use plexspaces_proto::node::v1::node_service_server::NodeServiceServer;
use plexspaces_proto::node::v1::{NodeRegistration, PingRequest};
use plexspaces_proto::v1::actor::{AskReplyRequest, SendMessageRequest};
use plexspaces_service_traits::{ActorTransportClient, NodeTransportClient};
use plexspaces_services::actor_service::ActorServiceImpl;
use plexspaces_services::node_service::NodeServiceImpl;
use plexspaces_test_utils::test_db::TestDb;
use serial_test::serial;

use super::test_helpers::{register_actor_for_tenant, test_runtime_actor_id};

const TENANT_A: &str = "tenant-a";
const TENANT_B: &str = "tenant-b";

/// Which node token node1 presents to node2.
enum Node1Token {
    /// Signed with the key node2 verifies against.
    ClusterKey,
    /// Signed with some other key.
    ForeignKey,
    /// None at all.
    Missing,
}

struct Cluster {
    node1: Arc<plexspaces_node::Node>,
    node2: Arc<plexspaces_node::Node>,
    node2_address: String,
    /// The key node2 verifies tokens against.
    cluster_key: Arc<JwtKeyPair>,
    _db: TestDb,
}

/// Serves node2's ActorService and NodeService behind the production gRPC auth layer.
async fn serve_node2(node2: &Arc<plexspaces_node::Node>, key: &Arc<JwtKeyPair>) -> String {
    let sl = node2.service_locator();
    let actors = ActorServiceImpl::new(sl.clone(), node2.id().as_str().to_string());
    let (host_metrics, process_sampler) = plexspaces_services::host_metrics::test_samplers();
    let nodes = NodeServiceImpl::new(
        sl,
        node2.id().as_str().to_string(),
        tokio::time::Instant::now(),
        host_metrics,
        process_sampler,
        std::sync::Arc::new(plexspaces_actor::FixedMetricsText("")),
    );
    let state = GrpcAuthState {
        policies: plexspaces_node::grpc_auth::AccessPolicies::default(),
        auth_disabled: false,
        jwt_key_pair: Some(key.clone()),
        token_repo: None,
        clock: Arc::new(plexspaces_common::SystemClock),
    };
    let (listener, app) = GrpcHttpServerBuilder::new("127.0.0.1:0".parse().unwrap())
        .grpc_service(ActorServiceServer::new(actors))
        .grpc_service(NodeServiceServer::new(nodes))
        .wrap_grpc_routes(move |routes| guard_grpc_routes(routes, state))
        .build()
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{}", addr)
}

async fn cluster(token: Node1Token) -> Cluster {
    let db = TestDb::new();
    let mut nodes = Vec::new();
    for name in ["auth-node1", "auth-node2"] {
        nodes.push(Arc::new(
            NodeBuilder::new(name)
                .with_shared_db_connection_string(db.url())
                .build()
                .await,
        ));
    }
    let node2 = nodes.pop().unwrap();
    let node1 = nodes.pop().unwrap();
    let cluster_key = Arc::new(JwtKeyPair::generate_es256().unwrap());
    let node2_address = serve_node2(&node2, &cluster_key).await;

    let signing_key = match token {
        Node1Token::ClusterKey => Some(cluster_key.clone()),
        Node1Token::ForeignKey => Some(Arc::new(JwtKeyPair::generate_es256().unwrap())),
        Node1Token::Missing => None,
    };
    if let Some(signing_key) = signing_key {
        let connections = node1
            .service_locator()
            .get_grpc_connection_manager()
            .await
            .unwrap();
        // Plaintext loopback test cluster: the opt-in applies and node2 is a configured seed.
        assert!(connections.enable_node_auth(
            Arc::new(NodeTokenMinter::new(signing_key, "auth-node1")),
            true
        ));
        connections.trust_peer(&node2_address);
    }
    let system = node1
        .service_locator()
        .request_context_for_system_operations()
        .await;
    node1
        .service_locator()
        .get_node_registry()
        .await
        .unwrap()
        .register_node(
            &system,
            NodeRegistration {
                node_id: "auth-node2".to_string(),
                node_address: node2_address.clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    Cluster {
        node1,
        node2,
        node2_address,
        cluster_key,
        _db: db,
    }
}

fn tenant_ctx(tenant: &str, namespace: &str) -> RequestContext {
    RequestContext::new_without_auth(tenant.to_string(), namespace.to_string())
}

fn tell_request(
    actor_id: &plexspaces_actor::ActorId,
    ctx: &RequestContext,
) -> tonic::Request<SendMessageRequest> {
    let mut request = tonic::Request::new(SendMessageRequest {
        request_id: ulid::Ulid::new().to_string(),
        namespace: actor_id.namespace().to_string(),
        actor_type: actor_id.actor_type().to_string(),
        actor_name: actor_id.name().to_string(),
        payload: b"{\"hello\":\"world\"}".to_vec(),
        message_type: "cast".to_string(),
        ..Default::default()
    });
    apply_request_context_to_grpc_metadata(ctx, request.metadata_mut());
    request
}

fn ping_request() -> PingRequest {
    PingRequest {
        request_id: ulid::Ulid::new().to_string(),
        source_node_id: "auth-node1".to_string(),
        sequence_number: 1,
        updates: vec![],
    }
}

/// Asserts that nothing connected to `listener` before now.
///
/// The test connects a probe of its own and expects it to be the first connection accepted:
/// the kernel queues connections in arrival order, so a dial that happened earlier would be
/// accepted first. This needs no wait and no timing, unlike polling `accept` once.
async fn assert_nothing_dialled(listener: &tokio::net::TcpListener) {
    let probe = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (_, first) = listener.accept().await.unwrap();
    assert_eq!(
        first,
        probe.local_addr().unwrap(),
        "a connection other than the test's probe reached the address"
    );
}

#[tokio::test]
#[serial]
async fn delegated_calls_between_authenticated_nodes_keep_tenant_and_namespace() {
    let c = cluster(Node1Token::ClusterKey).await;
    let sl = c.node1.service_locator();
    let connections = sl.get_grpc_connection_manager().await.unwrap();

    let actor_id = test_runtime_actor_id("worker", "auth-node2");
    let (mailbox, mut rx) = Mailbox::new(
        MailboxConfig::default(),
        actor_id.to_string(),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    register_actor_for_tenant(&c.node2, TENANT_A, &actor_id, Arc::new(mailbox)).await;

    // GetActorStates: the owning tenant sees the actor, another tenant does not.
    let states = GrpcRemoteActorStates::new(sl.get_node_registry().await.unwrap(), connections);
    let ids = vec![actor_id.to_string()];
    let own = states
        .actor_states(
            &tenant_ctx(TENANT_A, actor_id.namespace()),
            "auth-node2",
            &ids,
        )
        .await
        .expect("authenticated GetActorStates");
    assert_ne!(own[&ids[0]], ActorState::ActorStateTerminated as i32);
    let foreign = states
        .actor_states(
            &tenant_ctx(TENANT_B, actor_id.namespace()),
            "auth-node2",
            &ids,
        )
        .await
        .expect("authenticated GetActorStates");
    assert_eq!(
        foreign[&ids[0]],
        ActorState::ActorStateTerminated as i32,
        "tenant isolation holds across nodes"
    );

    let (actor_transport, node_transport) = sl
        .get_clients_manager()
        .await
        .unwrap()
        .grpc_transport_clients();

    // tell: delivered into the owning tenant's mailbox.
    actor_transport
        .send_message(
            "auth-node2",
            tell_request(&actor_id, &tenant_ctx(TENANT_A, actor_id.namespace())),
        )
        .await
        .expect("authenticated tell");
    assert!(
        rx.dequeue().await.is_some(),
        "message reached the actor of tenant-a"
    );

    // ask: only the authentication outcome is asserted, on an actor that does not exist.
    let mut ask = tonic::Request::new(AskReplyRequest {
        request_id: ulid::Ulid::new().to_string(),
        namespace: actor_id.namespace().to_string(),
        actor_type: "missing".to_string(),
        actor_name: "missing".to_string(),
        payload: b"{}".to_vec(),
        http_method: "POST".to_string(),
        ..Default::default()
    });
    apply_request_context_to_grpc_metadata(
        &tenant_ctx(TENANT_A, actor_id.namespace()),
        ask.metadata_mut(),
    );
    let status = actor_transport
        .ask_reply("auth-node2", ask)
        .await
        .unwrap_err();
    assert_eq!(
        status.code(),
        tonic::Code::NotFound,
        "ask must pass authentication and fail only because the actor is missing: {status}"
    );

    // Internal ping: no tenant at all.
    node_transport
        .ping(
            "auth-node2",
            &c.node2_address,
            ping_request(),
            std::time::Duration::from_secs(5),
        )
        .await
        .expect("internal ping is authorised without a tenant");
}

#[tokio::test]
#[serial]
async fn a_node_without_a_token_or_with_a_foreign_key_is_unauthenticated() {
    for token in [Node1Token::Missing, Node1Token::ForeignKey] {
        let c = cluster(token).await;
        let sl = c.node1.service_locator();
        let actor_id = test_runtime_actor_id("worker", "auth-node2");
        let (actor_transport, node_transport) = sl
            .get_clients_manager()
            .await
            .unwrap()
            .grpc_transport_clients();

        let tell = actor_transport
            .send_message(
                "auth-node2",
                tell_request(&actor_id, &tenant_ctx(TENANT_A, actor_id.namespace())),
            )
            .await
            .unwrap_err();
        assert_eq!(tell.code(), tonic::Code::Unauthenticated);
        let ping = node_transport
            .ping(
                "auth-node2",
                &c.node2_address,
                ping_request(),
                std::time::Duration::from_secs(5),
            )
            .await;
        let ping = ping.unwrap_err();
        let status = ping
            .downcast_ref::<tonic::Status>()
            .expect("the refusal stays a Status");
        assert_eq!(status.code(), tonic::Code::Unauthenticated);
        assert!(
            status
                .message()
                .starts_with("Ping to 'auth-node2' failed: "),
            "{status}"
        );

        let states = GrpcRemoteActorStates::new(
            sl.get_node_registry().await.unwrap(),
            sl.get_grpc_connection_manager().await.unwrap(),
        );
        assert!(states
            .actor_states(
                &tenant_ctx(TENANT_A, actor_id.namespace()),
                "auth-node2",
                &[actor_id.to_string()]
            )
            .await
            .is_none());
    }
}

#[tokio::test]
#[serial]
async fn a_node_token_cannot_be_used_for_the_wrong_kind_of_call() {
    let c = cluster(Node1Token::ClusterKey).await;
    let sl = c.node1.service_locator();
    let actor_id = test_runtime_actor_id("worker", "auth-node2");
    let (actor_transport, _) = sl
        .get_clients_manager()
        .await
        .unwrap()
        .grpc_transport_clients();

    // An internal (system scope) call on a method that is only delegable.
    let mut internal_tell = tell_request(&actor_id, &tenant_ctx(TENANT_A, actor_id.namespace()));
    NodeCallKind::Internal.apply(internal_tell.metadata_mut());
    let status = actor_transport
        .send_message("auth-node2", internal_tell)
        .await
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::PermissionDenied);

    // A delegated call without a tenant.
    let mut tenantless = internal_request(SendMessageRequest {
        request_id: ulid::Ulid::new().to_string(),
        ..Default::default()
    });
    NodeCallKind::Delegated.apply(tenantless.metadata_mut());
    let status = actor_transport
        .send_message("auth-node2", tenantless)
        .await
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
}

#[tokio::test]
#[serial]
async fn a_plaintext_peer_that_is_not_a_trusted_seed_never_receives_the_node_token() {
    let c = cluster(Node1Token::ClusterKey).await;
    let sl = c.node1.service_locator();
    // An attacker-controlled address the node can be made to resolve (for example through a
    // registry entry). It is not a seed, so the token must be withheld.
    let attacker = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let attacker_address = format!("http://{}", attacker.local_addr().unwrap());
    let connections = sl.get_grpc_connection_manager().await.unwrap();
    let channel = connections
        .get_node_service_connection("attacker", &attacker_address)
        .await
        .unwrap();
    let mut client =
        plexspaces_proto::node::v1::node_service_client::NodeServiceClient::new(channel);

    let status = client
        .ping(internal_request(ping_request()))
        .await
        .unwrap_err();

    assert_eq!(status.code(), tonic::Code::Unauthenticated);
    assert_nothing_dialled(&attacker).await;
}

#[tokio::test]
#[serial]
async fn a_user_cannot_make_a_node_dial_an_address_of_their_choosing() {
    use plexspaces_grpc_middleware::jwt::{sign_jwt_with_keypair, JwtClaims};
    use plexspaces_proto::node::v1::node_service_client::NodeServiceClient;
    use plexspaces_proto::node::v1::ConnectNodesRequest;

    let db = TestDb::new();
    let node2 = Arc::new(
        NodeBuilder::new("auth-node2")
            .with_shared_db_connection_string(db.url())
            .build()
            .await,
    );
    let key = Arc::new(JwtKeyPair::generate_es256().unwrap());
    let address = serve_node2(&node2, &key).await;
    let attacker = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let now = chrono::Utc::now().timestamp();
    let token = sign_jwt_with_keypair(
        &key,
        &JwtClaims {
            sub: "mallory".into(),
            exp: now + 600,
            iat: now,
            iss: "plexspaces".into(),
            aud: vec![],
            tenant_id: TENANT_A.into(),
            roles: vec![],
            groups: vec![],
            is_admin: true,
            ..Default::default()
        },
    )
    .unwrap();
    let mut client = NodeServiceClient::connect(address).await.unwrap();
    let mut request = tonic::Request::new(ConnectNodesRequest {
        node_addresses: vec![attacker.local_addr().unwrap().to_string()],
        ..Default::default()
    });
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());

    let status = client.connect_nodes(request).await.unwrap_err();

    assert_eq!(
        status.code(),
        tonic::Code::PermissionDenied,
        "even a tenant admin is refused"
    );
    assert_nothing_dialled(&attacker).await;
}

fn delete_request(
    actor_id: &plexspaces_actor::ActorId,
    ctx: &RequestContext,
) -> tonic::Request<DeleteActorRequest> {
    let mut request = tonic::Request::new(DeleteActorRequest {
        request_id: ulid::Ulid::new().to_string(),
        actor_id: actor_id.to_string(),
        namespace: ctx.namespace().to_string(),
        ..Default::default()
    });
    apply_request_context_to_grpc_metadata(ctx, request.metadata_mut());
    request
}

fn peer_link_request(
    actor_id: &plexspaces_actor::ActorId,
    linked_actor_id: &plexspaces_actor::ActorId,
    ctx: &RequestContext,
) -> tonic::Request<LinkActorRequest> {
    let mut request = tonic::Request::new(LinkActorRequest {
        request_id: ulid::Ulid::new().to_string(),
        actor_id: actor_id.to_string(),
        linked_actor_id: linked_actor_id.to_string(),
    });
    apply_request_context_to_grpc_metadata(ctx, request.metadata_mut());
    request
}

#[tokio::test]
#[serial]
async fn a_delegated_remote_stop_reaches_the_callers_tenant_only() {
    let c = cluster(Node1Token::ClusterKey).await;
    let sl = c.node1.service_locator();
    let actor_id = test_runtime_actor_id("worker", "auth-node2");
    let (mailbox, _rx) = Mailbox::new(
        MailboxConfig::default(),
        actor_id.to_string(),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    register_actor_for_tenant(&c.node2, TENANT_A, &actor_id, Arc::new(mailbox)).await;
    let registry = c.node2.service_locator().actor_registry().await.unwrap();
    let owner = tenant_ctx(TENANT_A, actor_id.namespace());
    let stranger = tenant_ctx(TENANT_B, actor_id.namespace());
    let channel = sl
        .get_clients_manager()
        .await
        .unwrap()
        .actor_service_client("auth-node2")
        .await
        .unwrap();
    let mut client = plexspaces_actor::grpc_client!(plexspaces_proto::ActorServiceClient, channel);

    // Another tenant's delegated stop names the actor and does not touch it.
    let status = client
        .delete_actor(delete_request(&actor_id, &stranger))
        .await
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::NotFound, "{status}");
    assert!(
        registry.is_actor_registered(&owner, &actor_id).await,
        "the foreign stop left the actor"
    );

    client
        .delete_actor(delete_request(&actor_id, &owner))
        .await
        .expect("the owner's delegated stop");
    assert!(
        !registry.is_actor_registered(&owner, &actor_id).await,
        "the owner's stop removed the actor"
    );
}

#[tokio::test]
#[serial]
async fn only_a_delegated_node_call_is_admitted_to_the_peer_link_and_the_stop() {
    use plexspaces_grpc_middleware::jwt::{sign_jwt_with_keypair, JwtClaims};

    let c = cluster(Node1Token::ClusterKey).await;
    let sl = c.node1.service_locator();
    let actor_id = test_runtime_actor_id("worker", "auth-node2");
    let other_id = test_runtime_actor_id("other-worker", "auth-node2");
    for id in [&actor_id, &other_id] {
        let (mailbox, _rx) = Mailbox::new(
            MailboxConfig::default(),
            id.to_string(),
            String::new(),
            String::new(),
            None,
            None,
        )
        .await
        .unwrap();
        register_actor_for_tenant(&c.node2, TENANT_A, id, Arc::new(mailbox)).await;
    }
    let owner = tenant_ctx(TENANT_A, actor_id.namespace());
    let channel = sl
        .get_clients_manager()
        .await
        .unwrap()
        .actor_service_client("auth-node2")
        .await
        .unwrap();
    let mut node_client =
        plexspaces_actor::grpc_client!(plexspaces_proto::ActorServiceClient, channel);

    // Control: a delegated peer link of two distinct actors is admitted, so the refusals below
    // come from the caller's kind and not from the request.
    node_client
        .peer_link_actor(peer_link_request(&actor_id, &other_id, &owner))
        .await
        .expect("a delegated peer link");
    let registry = c.node2.service_locator().actor_registry().await.unwrap();
    assert_eq!(
        registry.get_links(&owner, &actor_id).await,
        vec![other_id.clone()]
    );

    // A node token with the internal kind: the stop and the peer link are delegated-only.
    let mut internal_stop = delete_request(&actor_id, &owner);
    NodeCallKind::Internal.apply(internal_stop.metadata_mut());
    let status = node_client.delete_actor(internal_stop).await.unwrap_err();
    assert_eq!(status.code(), tonic::Code::PermissionDenied, "{status}");
    assert!(
        registry.is_actor_registered(&owner, &actor_id).await,
        "the refused stop left the actor"
    );
    let mut internal_link = peer_link_request(&actor_id, &other_id, &owner);
    NodeCallKind::Internal.apply(internal_link.metadata_mut());
    let status = node_client
        .peer_link_actor(internal_link)
        .await
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::PermissionDenied, "{status}");

    // A user token, even an admin's, never reaches the peer RPCs.
    let now = chrono::Utc::now().timestamp();
    let token = sign_jwt_with_keypair(
        &c.cluster_key,
        &JwtClaims {
            sub: "mallory".into(),
            exp: now + 600,
            iat: now,
            iss: "plexspaces".into(),
            aud: vec![],
            tenant_id: TENANT_A.into(),
            roles: vec![],
            groups: vec![],
            is_admin: true,
            ..Default::default()
        },
    )
    .unwrap();
    let mut user_client = plexspaces_proto::ActorServiceClient::connect(c.node2_address.clone())
        .await
        .unwrap();
    let mut user_link = tonic::Request::new(LinkActorRequest {
        request_id: ulid::Ulid::new().to_string(),
        actor_id: actor_id.to_string(),
        linked_actor_id: other_id.to_string(),
    });
    user_link
        .metadata_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    let status = user_client.peer_link_actor(user_link).await.unwrap_err();
    assert_eq!(status.code(), tonic::Code::PermissionDenied, "{status}");
}
