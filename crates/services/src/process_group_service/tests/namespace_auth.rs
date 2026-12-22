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

//! Namespace authorization of the ProcessGroup gRPC surface, with authentication on: the final
//! context namespace of every method (the empty one included) and the namespace of the member
//! actor id of JoinGroup/LeaveGroup, for the callers of the shared table.

use super::*;
use plexspaces_actor::namespace_test_callers::{
    assert_outcome, denied_message, request, Case, CALLERS, OTHER, OWN, TENANT,
};
use plexspaces_proto::processgroups::v1::{
    process_group_service_server::ProcessGroupService as _, JoinGroupRequest, LeaveGroupRequest,
    ListGroupsRequest,
};
use tonic::Code;

struct AuthFixture {
    grpc: ProcessGroupServiceGrpc,
    inner: Arc<ProcessGroupServiceImpl>,
}

/// The gRPC surface on a locator with authentication on and a group `g` in `(TENANT, OWN)`.
async fn auth_fixture() -> AuthFixture {
    let locator = Arc::new(ServiceLocatorImpl::new());
    // Frozen as the node does at start, so PLEXSPACES_DISABLE_AUTH set by other tests of this
    // process cannot switch authentication off under these.
    locator.freeze_auth_disabled(false).unwrap();
    locator
        .register_object_registry(plexspaces_actor::in_memory_object_registry().await)
        .await;
    locator
        .register_security_config(plexspaces_proto::node::v1::SecurityConfig {
            disable_auth: false,
            ..Default::default()
        })
        .await.expect("valid security config");
    let inner = Arc::new(ProcessGroupServiceImpl::new(
        locator.clone(),
        "node-1".to_string(),
        NODE_ADDRESS.to_string(),
        Arc::new(crate::metrics_service::RecordingMetricsAccess::default()),
    ));
    inner.create_group(&ctx(TENANT, OWN), "g").await.unwrap();
    AuthFixture {
        grpc: ProcessGroupServiceGrpc::new(inner.clone(), locator),
        inner,
    }
}

fn member_in(namespace: &str) -> String {
    format!("m1//worker::{namespace}@node-1")
}

#[tokio::test]
async fn join_group_authorizes_the_context_namespace_and_the_member_namespace() {
    let f = auth_fixture().await;
    for caller in &CALLERS {
        for case in Case::ALL {
            let message = JoinGroupRequest {
                group_name: "g".to_string(),
                actor_id: member_in(case.embedded()),
                ..Default::default()
            };
            let result = f.grpc.join_group(request(caller, case, message)).await;
            // A caller that passes joins the group of its own namespace, or finds no group when
            // it names no namespace.
            let label = format!("{} / {:?}", caller.name, case);
            assert_outcome(
                &label,
                result,
                caller.is_denied(case),
                &[Code::Ok, Code::NotFound],
            );
        }
    }
}

#[tokio::test]
async fn leave_group_authorizes_the_context_namespace_and_the_member_namespace() {
    let f = auth_fixture().await;
    for caller in &CALLERS {
        for case in Case::ALL {
            let message = LeaveGroupRequest {
                group_name: "g".to_string(),
                actor_id: member_in(case.embedded()),
                ..Default::default()
            };
            let result = f.grpc.leave_group(request(caller, case, message)).await;
            // A member that never joined is not in the group.
            let label = format!("{} / {:?}", caller.name, case);
            assert_outcome(&label, result, caller.is_denied(case), &[Code::NotFound]);
        }
    }
}

#[tokio::test]
async fn a_refused_join_records_no_member() {
    let f = auth_fixture().await;
    let restricted = &CALLERS[0];
    let message = JoinGroupRequest {
        group_name: "g".to_string(),
        actor_id: member_in(OTHER),
        ..Default::default()
    };

    let denied = f
        .grpc
        .join_group(request(restricted, Case::Own, message))
        .await
        .unwrap_err();

    assert_eq!(
        (denied.code(), denied.message()),
        (Code::PermissionDenied, denied_message().as_str())
    );
    assert!(f
        .inner
        .get_members(&ctx(TENANT, OWN), "g")
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn a_refused_leave_answers_alike_for_a_member_that_exists_and_one_that_does_not() {
    let f = auth_fixture().await;
    f.inner
        .join_group(&ctx(TENANT, OWN), "g", &member_in(OTHER), vec![])
        .await
        .unwrap();
    let restricted = &CALLERS[0];
    let leave = |actor_id: String| {
        let message = LeaveGroupRequest {
            group_name: "g".to_string(),
            actor_id,
            ..Default::default()
        };
        f.grpc.leave_group(request(restricted, Case::Own, message))
    };

    let existing = leave(member_in(OTHER)).await.unwrap_err();
    let missing = leave("other//worker::ns-b@node-1".to_string())
        .await
        .unwrap_err();

    assert_eq!(
        (existing.code(), existing.message()),
        (Code::PermissionDenied, denied_message().as_str())
    );
    assert_eq!(
        (existing.code(), existing.message()),
        (missing.code(), missing.message())
    );
    // The refused leave removed nothing.
    assert_eq!(
        f.inner
            .get_members(&ctx(TENANT, OWN), "g")
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn a_bare_member_id_names_no_namespace() {
    let f = auth_fixture().await;
    let message = JoinGroupRequest {
        group_name: "g".to_string(),
        actor_id: "bare-actor".to_string(),
        ..Default::default()
    };

    f.grpc
        .join_group(request(&CALLERS[0], Case::Own, message))
        .await
        .unwrap();

    assert_eq!(
        f.inner.get_members(&ctx(TENANT, OWN), "g").await.unwrap(),
        ["bare-actor"]
    );
}

/// Runs `call` for every caller with the header-only cases (`Own`, `Empty`: the namespace of these
/// methods is the context's, so `Other` differs from `Own` in nothing) and asserts the outcome
/// against the caller's table. A caller that passes ends with one of `reached`.
async fn for_every_caller_with_a_header<F, Fut, T>(method: &str, reached: &[Code], call: F)
where
    F: Fn(&'static plexspaces_actor::namespace_test_callers::Caller, Case) -> Fut,
    Fut: std::future::Future<Output = Result<T, tonic::Status>>,
    T: std::fmt::Debug,
{
    for caller in &CALLERS {
        for case in [Case::Own, Case::Empty] {
            let label = format!("{method}: {} / {:?}", caller.name, case);
            assert_outcome(
                &label,
                call(caller, case).await,
                caller.is_denied(case),
                reached,
            );
        }
    }
}

#[tokio::test]
async fn every_method_refuses_an_empty_namespace_for_a_caller_without_a_wildcard() {
    use plexspaces_proto::processgroups::v1::{
        CreateGroupRequest, DeleteGroupRequest, GetLocalMembersRequest, GetMembersRequest,
        PublishToGroupRequest,
    };
    let f = auth_fixture().await;
    let g = || "g".to_string();
    let reached = [
        Code::Ok,
        Code::NotFound,
        Code::AlreadyExists,
        Code::InvalidArgument,
    ];
    for_every_caller_with_a_header("list_groups", &[Code::Ok], |c, case| {
        f.grpc
            .list_groups(request(c, case, ListGroupsRequest::default()))
    })
    .await;
    for_every_caller_with_a_header("create_group", &reached, |c, case| {
        let message = CreateGroupRequest {
            group_name: "created".to_string(),
            ..Default::default()
        };
        f.grpc.create_group(request(c, case, message))
    })
    .await;
    for_every_caller_with_a_header("delete_group", &reached, |c, case| {
        let message = DeleteGroupRequest {
            group_name: "created".to_string(),
            ..Default::default()
        };
        f.grpc.delete_group(request(c, case, message))
    })
    .await;
    for_every_caller_with_a_header("get_members", &reached, |c, case| {
        f.grpc.get_members(request(
            c,
            case,
            GetMembersRequest {
                group_name: g(),
                ..Default::default()
            },
        ))
    })
    .await;
    for_every_caller_with_a_header("get_local_members", &reached, |c, case| {
        f.grpc.get_local_members(request(
            c,
            case,
            GetLocalMembersRequest {
                group_name: g(),
                ..Default::default()
            },
        ))
    })
    .await;
    // No message: a caller that passes is told so (`InvalidArgument`), which proves it got past.
    for_every_caller_with_a_header("publish_to_group", &reached, |c, case| {
        f.grpc.publish_to_group(request(
            c,
            case,
            PublishToGroupRequest {
                group_name: g(),
                ..Default::default()
            },
        ))
    })
    .await;
}

#[tokio::test]
async fn a_body_namespace_that_differs_from_the_context_is_invalid() {
    use plexspaces_proto::processgroups::v1::CreateGroupRequest;
    let f = auth_fixture().await;
    let restricted = &CALLERS[0];
    let create = |namespace: &str| CreateGroupRequest {
        group_name: "created".to_string(),
        namespace: namespace.to_string(),
        ..Default::default()
    };
    let differing = f
        .grpc
        .create_group(request(restricted, Case::Own, create(OTHER)))
        .await
        .unwrap_err();
    assert_eq!(differing.code(), Code::InvalidArgument);
    let listed = f
        .grpc
        .list_groups(request(
            restricted,
            Case::Own,
            ListGroupsRequest {
                namespace: OTHER.to_string(),
                ..Default::default()
            },
        ))
        .await
        .unwrap_err();
    assert_eq!(listed.code(), Code::InvalidArgument);
    // The same namespace, or none, is accepted.
    f.grpc
        .create_group(request(restricted, Case::Own, create(OWN)))
        .await
        .unwrap();
    f.grpc
        .create_group(request(
            restricted,
            Case::Own,
            CreateGroupRequest {
                group_name: "created-again".to_string(),
                ..Default::default()
            },
        ))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_group_name_that_could_collide_with_a_member_key_is_invalid_argument() {
    use plexspaces_proto::processgroups::v1::CreateGroupRequest;
    let f = auth_fixture().await;
    for name in ["g:member:x", "g:member", "bell\u{7}"] {
        let status = f
            .grpc
            .create_group(request(
                &CALLERS[0],
                Case::Own,
                CreateGroupRequest {
                    group_name: name.to_string(),
                    ..Default::default()
                },
            ))
            .await
            .unwrap_err();
        assert_eq!(status.code(), Code::InvalidArgument, "{name:?}");
    }
}

#[tokio::test]
async fn a_caller_of_another_tenant_sees_nothing_of_the_group() {
    let f = auth_fixture().await;
    let mut other_tenant = request(&CALLERS[1], Case::Own, ListGroupsRequest::default());
    other_tenant
        .metadata_mut()
        .insert("x-tenant-id", "t2".parse().unwrap());
    let listed = f.grpc.list_groups(other_tenant).await.unwrap().into_inner();
    assert!(listed.groups.is_empty());
    // The tenant of the group still sees it.
    let own = f
        .grpc
        .list_groups(request(
            &CALLERS[1],
            Case::Own,
            ListGroupsRequest::default(),
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(own.groups.len(), 1);
}
