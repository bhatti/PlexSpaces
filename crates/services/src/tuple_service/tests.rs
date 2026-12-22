// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
//
// PlexSpaces is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with PlexSpaces. If not, see <https://www.gnu.org/licenses/>.

//! Tests for the gRPC TupleSpace service: status mapping and per-tenant isolation.

use super::*;
use plexspaces_proto::tuplespace::v1::{
    tuple_field::Value as ProtoValue, TupleField as ProtoTupleField,
};
use tonic::Code;

use crate::service_locator::ServiceLocatorImpl;

// Helper to create proto field
fn proto_int(v: i64) -> ProtoTupleField {
    ProtoTupleField {
        value: Some(ProtoValue::Integer(v)),
    }
}

fn proto_float(v: f64) -> ProtoTupleField {
    ProtoTupleField {
        value: Some(ProtoValue::Float(v)),
    }
}

fn proto_string(v: &str) -> ProtoTupleField {
    ProtoTupleField {
        value: Some(ProtoValue::String(v.to_string())),
    }
}

fn proto_bool(v: bool) -> ProtoTupleField {
    ProtoTupleField {
        value: Some(ProtoValue::Boolean(v)),
    }
}

fn proto_wildcard() -> ProtoTupleField {
    ProtoTupleField {
        value: Some(ProtoValue::Wildcard(true)),
    }
}

#[test]
fn test_tuplespace_error_to_status_not_found() {
    let err = TupleSpaceError::NotFound;
    let status = TupleSpaceServiceImpl::tuplespace_error_to_status(err);
    assert_eq!(status.code(), Code::NotFound);
}

#[test]
fn test_tuplespace_error_to_status_pattern_error() {
    let err = TupleSpaceError::PatternError("invalid pattern".to_string());
    let status = TupleSpaceServiceImpl::tuplespace_error_to_status(err);
    assert_eq!(status.code(), Code::InvalidArgument);
    assert!(status.message().contains("Pattern error"));
}

#[test]
fn test_tuplespace_error_to_status_lease_error() {
    let err = TupleSpaceError::LeaseError("expired".to_string());
    let status = TupleSpaceServiceImpl::tuplespace_error_to_status(err);
    assert_eq!(status.code(), Code::FailedPrecondition);
    assert!(status.message().contains("Lease error"));
}

#[test]
fn test_tuplespace_error_to_status_invalid_configuration() {
    let err = TupleSpaceError::InvalidConfiguration("bad config".to_string());
    let status = TupleSpaceServiceImpl::tuplespace_error_to_status(err);
    assert_eq!(status.code(), Code::InvalidArgument);
    assert!(status.message().contains("Invalid configuration"));
}

#[test]
fn test_tuplespace_error_to_status_not_implemented() {
    let err = TupleSpaceError::NotImplemented("future feature".to_string());
    let status = TupleSpaceServiceImpl::tuplespace_error_to_status(err);
    assert_eq!(status.code(), Code::Unimplemented);
}

#[test]
fn test_tuplespace_error_to_status_other() {
    let err = TupleSpaceError::IoError("disk error".to_string());
    let status = TupleSpaceServiceImpl::tuplespace_error_to_status(err);
    assert_eq!(status.code(), Code::Internal);
}

fn make_tuple(fields: Vec<ProtoTupleField>) -> ProtoTuple {
    ProtoTuple {
        id: String::new(),
        fields,
        timestamp: None,
        lease: None,
        metadata: std::collections::HashMap::new(),
        location: None,
    }
}

fn write_req(fields_list: Vec<Vec<ProtoTupleField>>) -> Request<WriteRequest> {
    Request::new(WriteRequest {
        tuples: fields_list.into_iter().map(make_tuple).collect(),
        transaction_id: String::new(),
        request_id: ulid::Ulid::new().to_string(),
    })
}

fn read_req(fields: Vec<ProtoTupleField>, max_results: i32, take: bool) -> Request<ReadRequest> {
    Request::new(ReadRequest {
        template: Some(make_tuple(fields)),
        timeout: None,
        blocking: false,
        take,
        max_results,
        transaction_id: String::new(),
        spatial_filter: None,
        request_id: ulid::Ulid::new().to_string(),
    })
}

async fn make_test_service() -> TupleSpaceServiceImpl {
    let sl = Arc::new(ServiceLocatorImpl::new());
    sl.register_security_config(plexspaces_proto::node::v1::SecurityConfig {
        disable_auth: true,
        oidc: None,
        ..Default::default()
    })
    .await.expect("valid security config");
    sl.register_tuplespace_factory(Arc::new(
        plexspaces_tuplespace::TupleSpaceFactory::in_memory(),
    ))
    .await;
    TupleSpaceServiceImpl::new(sl, std::sync::Arc::new(plexspaces_actor::NoMetricScopes))
}

/// Tags a request with the caller's tenant and namespace, as the auth interceptor would.
fn as_tenant<T>(mut request: Request<T>, tenant: &str, namespace: &str) -> Request<T> {
    request
        .metadata_mut()
        .insert("x-tenant-id", tenant.parse().unwrap());
    request
        .metadata_mut()
        .insert("x-namespace", namespace.parse().unwrap());
    request
}

#[tokio::test]
async fn test_clear_and_stats_cover_every_arity_and_only_the_callers_scope() {
    let service = make_test_service().await;
    service
        .write(as_tenant(
            write_req(vec![
                vec![proto_int(1)],
                vec![proto_int(1), proto_int(2)],
                vec![proto_int(1), proto_int(2), proto_int(3)],
            ]),
            "tenant-a",
            "ns",
        ))
        .await
        .unwrap();
    service
        .write(as_tenant(
            write_req(vec![vec![proto_int(9)]]),
            "tenant-b",
            "ns",
        ))
        .await
        .unwrap();

    let stats_of =
        |tenant: &'static str| service.get_stats(as_tenant(Request::new(Empty {}), tenant, "ns"));
    let a = stats_of("tenant-a")
        .await
        .unwrap()
        .into_inner()
        .stats
        .unwrap();
    assert_eq!(a.tuple_count, 3, "all arities are counted");
    assert_eq!(a.write_operations, 3, "stats are the caller's own");
    let b = stats_of("tenant-b")
        .await
        .unwrap()
        .into_inner()
        .stats
        .unwrap();
    assert_eq!((b.tuple_count, b.write_operations), (1, 1));

    service
        .clear(as_tenant(Request::new(Empty {}), "tenant-a", "ns"))
        .await
        .unwrap();

    let a = stats_of("tenant-a")
        .await
        .unwrap()
        .into_inner()
        .stats
        .unwrap();
    assert_eq!(a.tuple_count, 0, "clear removes tuples of every arity");
    let b = stats_of("tenant-b")
        .await
        .unwrap()
        .into_inner()
        .stats
        .unwrap();
    assert_eq!(b.tuple_count, 1, "clear must not touch another tenant");
}

#[tokio::test]
async fn test_tenants_are_isolated_through_grpc() {
    let service = make_test_service().await;

    service
        .write(as_tenant(
            write_req(vec![vec![proto_int(7)]]),
            "tenant-a",
            "ns",
        ))
        .await
        .unwrap();

    let as_a = service
        .read(as_tenant(
            read_req(vec![proto_wildcard()], 10, false),
            "tenant-a",
            "ns",
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(as_a.tuples.len(), 1);

    let as_b = service
        .read(as_tenant(
            read_req(vec![proto_wildcard()], 10, false),
            "tenant-b",
            "ns",
        ))
        .await
        .unwrap()
        .into_inner();
    assert!(
        as_b.tuples.is_empty(),
        "tenant-b must not see tenant-a tuples"
    );

    let taken_by_b = service
        .take(as_tenant(
            read_req(vec![proto_wildcard()], 10, true),
            "tenant-b",
            "ns",
        ))
        .await
        .unwrap()
        .into_inner();
    assert!(
        taken_by_b.tuples.is_empty(),
        "tenant-b must not take tenant-a tuples"
    );

    let other_ns = service
        .read(as_tenant(
            read_req(vec![proto_wildcard()], 10, false),
            "tenant-a",
            "other-ns",
        ))
        .await
        .unwrap()
        .into_inner();
    assert!(
        other_ns.tuples.is_empty(),
        "another namespace must not see the tuple"
    );
}

#[tokio::test]
async fn test_grpc_service_integration() {
    let service = make_test_service().await;

    // --- write and read back ---
    let resp = service
        .write(write_req(vec![vec![proto_int(42), proto_string("hello")]]))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(resp.tuple_ids.len(), 1);

    let resp = service
        .read(read_req(vec![proto_int(42), proto_wildcard()], 1, false))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(resp.tuples.len(), 1);
    assert_eq!(
        resp.tuples[0].fields[0].value,
        Some(ProtoValue::Integer(42))
    );
    assert_eq!(
        resp.tuples[0].fields[1].value,
        Some(ProtoValue::String("hello".to_string()))
    );

    // --- write multiple, pattern-match ---
    service
        .write(write_req(vec![
            vec![proto_string("sensor"), proto_int(1), proto_float(23.5)],
            vec![proto_string("sensor"), proto_int(2), proto_float(24.1)],
            vec![proto_string("actuator"), proto_int(1), proto_bool(true)],
        ]))
        .await
        .unwrap();

    let resp = service
        .read(read_req(
            vec![proto_string("sensor"), proto_wildcard(), proto_wildcard()],
            10,
            false,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(resp.tuples.len(), 2);

    // --- take removes tuple ---
    service
        .write(write_req(vec![vec![proto_string("task"), proto_int(99)]]))
        .await
        .unwrap();
    let resp = service
        .take(read_req(
            vec![proto_string("task"), proto_wildcard()],
            1,
            false,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(resp.tuples.len(), 1);
    let resp = service
        .read(read_req(
            vec![proto_string("task"), proto_wildcard()],
            1,
            false,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(resp.tuples.len(), 0);

    // --- count ---
    service
        .write(write_req(vec![
            vec![proto_string("ev"), proto_string("login")],
            vec![proto_string("ev"), proto_string("logout")],
            vec![proto_string("ev"), proto_string("login")],
        ]))
        .await
        .unwrap();
    let resp = service
        .count(Request::new(CountRequest {
            template: Some(make_tuple(vec![proto_string("ev"), proto_wildcard()])),
            transaction_id: String::new(),
            spatial_filter: None,
            request_id: ulid::Ulid::new().to_string(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(resp.count, 3);

    // --- exists before and after write ---
    let exists_tmpl = make_tuple(vec![proto_string("cfg"), proto_string("timeout")]);
    let resp = service
        .exists(Request::new(ExistsRequest {
            template: Some(exists_tmpl.clone()),
            transaction_id: String::new(),
            request_id: ulid::Ulid::new().to_string(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert!(!resp.exists);

    service
        .write(write_req(vec![vec![
            proto_string("cfg"),
            proto_string("timeout"),
        ]]))
        .await
        .unwrap();

    let resp = service
        .exists(Request::new(ExistsRequest {
            template: Some(make_tuple(vec![proto_string("cfg"), proto_wildcard()])),
            transaction_id: String::new(),
            request_id: ulid::Ulid::new().to_string(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert!(resp.exists);

    // --- clear then count zero ---
    service
        .write(write_req(vec![vec![proto_int(1)], vec![proto_int(2)]]))
        .await
        .unwrap();
    service.clear(Request::new(Empty {})).await.unwrap();
    let resp = service
        .count(Request::new(CountRequest {
            template: Some(make_tuple(vec![proto_wildcard()])),
            transaction_id: String::new(),
            spatial_filter: None,
            request_id: ulid::Ulid::new().to_string(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(resp.count, 0);

    // --- stats tracking ---
    service
        .write(write_req(vec![vec![proto_int(10)], vec![proto_int(20)]]))
        .await
        .unwrap();
    service
        .read(read_req(vec![proto_wildcard()], 1, false))
        .await
        .unwrap();
    let stats = service
        .get_stats(Request::new(Empty {}))
        .await
        .unwrap()
        .into_inner()
        .stats
        .unwrap();
    assert!(stats.tuple_count >= 2);
    assert!(stats.write_operations >= 2);
    assert!(stats.read_operations >= 1);

    // --- validation: empty write ---
    let err = service
        .write(Request::new(WriteRequest {
            tuples: vec![],
            transaction_id: String::new(),
            request_id: ulid::Ulid::new().to_string(),
        }))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument);

    // --- validation: missing read template ---
    let err = service
        .read(Request::new(ReadRequest {
            template: None,
            timeout: None,
            blocking: false,
            take: false,
            max_results: 1,
            transaction_id: String::new(),
            spatial_filter: None,
            request_id: ulid::Ulid::new().to_string(),
        }))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument);

    // --- unimplemented stubs ---
    assert_eq!(
        service
            .subscribe(Request::new(
                plexspaces_proto::tuplespace::v1::SubscribeRequest {
                    template: None,
                    qos: 0,
                    actions: 0,
                    callback_url: String::new(),
                    request_id: ulid::Ulid::new().to_string(),
                }
            ))
            .await
            .unwrap_err()
            .code(),
        Code::Unimplemented
    );
    assert_eq!(
        service
            .unsubscribe(Request::new(
                plexspaces_proto::tuplespace::v1::UnsubscribeRequest {
                    subscription_id: String::new(),
                    request_id: ulid::Ulid::new().to_string(),
                }
            ))
            .await
            .unwrap_err()
            .code(),
        Code::Unimplemented
    );
    assert_eq!(
        service
            .begin_transaction(Request::new(
                plexspaces_proto::tuplespace::v1::BeginTransactionRequest {
                    isolation_level: 0,
                    timeout: None,
                    request_id: ulid::Ulid::new().to_string(),
                }
            ))
            .await
            .unwrap_err()
            .code(),
        Code::Unimplemented
    );
    assert_eq!(
        service
            .commit_transaction(Request::new(
                plexspaces_proto::tuplespace::v1::CommitTransactionRequest {
                    transaction_id: String::new(),
                    request_id: ulid::Ulid::new().to_string(),
                }
            ))
            .await
            .unwrap_err()
            .code(),
        Code::Unimplemented
    );
    assert_eq!(
        service
            .abort_transaction(Request::new(
                plexspaces_proto::tuplespace::v1::AbortTransactionRequest {
                    transaction_id: String::new(),
                    request_id: ulid::Ulid::new().to_string(),
                }
            ))
            .await
            .unwrap_err()
            .code(),
        Code::Unimplemented
    );
    assert_eq!(
        service
            .renew_lease(Request::new(
                plexspaces_proto::tuplespace::v1::RenewLeaseRequest {
                    tuple_id: String::new(),
                    new_ttl: None,
                    request_id: ulid::Ulid::new().to_string(),
                }
            ))
            .await
            .unwrap_err()
            .code(),
        Code::Unimplemented
    );
}

fn scope_of(tenant: &str, namespace: &str) -> plexspaces_actor::RequestContext {
    <plexspaces_actor::RequestContext as plexspaces_actor::RequestContextExt>::new_without_auth(
        tenant.to_string(),
        namespace.to_string(),
    )
}

/// The `namespace` label values of everything `record` emitted for `contexts`.
fn recorded_namespaces(
    service: &TupleSpaceServiceImpl,
    contexts: &[plexspaces_actor::RequestContext],
) -> std::collections::BTreeSet<String> {
    use metrics_util::debugging::DebuggingRecorder;

    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    metrics::with_local_recorder(&recorder, || {
        for ctx in contexts {
            service.record("write", ctx);
        }
    });
    snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .flat_map(|(key, _, _, _)| {
            key.key()
                .labels()
                .filter(|l| l.key() == "namespace")
                .map(|l| l.value().to_string())
                .collect::<Vec<_>>()
        })
        .collect()
}

#[tokio::test]
async fn request_metrics_use_a_bounded_number_of_namespace_labels() {
    let service = make_test_service().await;
    let contexts: Vec<_> = (0..500)
        .map(|n| scope_of("tenant", &format!("caller-chosen-{n}")))
        .collect();
    for ctx in &contexts {
        service.admit_scope(ctx).await;
    }

    // The tenant's own scopes plus the shared one.
    let namespaces = recorded_namespaces(&service, &contexts);
    assert_eq!(
        namespaces.len(),
        plexspaces_actor::MAX_SCOPES_PER_TENANT + 1
    );
    assert!(namespaces.contains(plexspaces_actor::OTHER_SCOPE_LABEL));
}

#[tokio::test]
async fn counting_a_request_never_takes_a_slot() {
    let service = make_test_service().await;
    let contexts: Vec<_> = (0..500)
        .map(|n| scope_of(&format!("tenant-{n}"), &format!("ns-{n}")))
        .collect();

    let namespaces = recorded_namespaces(&service, &contexts);

    assert_eq!(
        namespaces.into_iter().collect::<Vec<_>>(),
        [plexspaces_actor::OTHER_SCOPE_LABEL]
    );
    assert_eq!(service.metric_scopes.admitted(), 0);
}

#[tokio::test]
async fn a_flood_of_requests_that_open_no_space_takes_no_slots_here_or_in_the_metrics_service() {
    let metrics = Arc::new(crate::metrics_service::RecordingMetricsAccess::default());
    // Authentication is frozen on (as the node does at start), so no environment variable set by
    // a test elsewhere in the process can change the outcome: every request is unauthenticated.
    let sl = Arc::new(ServiceLocatorImpl::new());
    sl.freeze_auth_disabled(false).unwrap();
    let service = TupleSpaceServiceImpl::new(sl, metrics.clone());

    for n in 0..200 {
        let mut request = write_req(vec![vec![proto_int(1)]]);
        request
            .metadata_mut()
            .insert("x-namespace", format!("forged-{n}").parse().unwrap());
        let refused = service.write(request).await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::Unauthenticated, "{refused}");
    }

    assert_eq!(service.metric_scopes.admitted(), 0);
    assert!(metrics.admitted().is_empty());
}

#[tokio::test]
async fn opening_a_space_for_a_verified_tenant_admits_its_scope_to_the_metrics_service() {
    let metrics = Arc::new(crate::metrics_service::RecordingMetricsAccess::default());
    let sl = Arc::new(ServiceLocatorImpl::new());
    sl.register_security_config(plexspaces_proto::node::v1::SecurityConfig {
        disable_auth: true,
        ..Default::default()
    })
    .await.expect("valid security config");
    sl.register_tuplespace_factory(Arc::new(
        plexspaces_tuplespace::TupleSpaceFactory::in_memory(),
    ))
    .await;
    let service = TupleSpaceServiceImpl::new(sl, metrics.clone());

    service
        .write(as_tenant(
            write_req(vec![vec![proto_int(1)]]),
            "tenant-a",
            "prod",
        ))
        .await
        .unwrap();

    assert_eq!(
        metrics.admitted(),
        [("tenant-a".to_string(), "prod".to_string())]
    );
    assert_eq!(
        service.metric_scopes.get("tenant-a", "prod").namespace,
        "prod"
    );
}

mod namespace_auth {
    use super::*;
    use plexspaces_actor::namespace_test_callers::{assert_outcome, request, Case, CALLERS, OTHER};

    /// The body of a request writing one tuple.
    fn one_tuple() -> plexspaces_proto::tuplespace::v1::WriteRequest {
        write_req(vec![vec![proto_int(1)]]).into_inner()
    }

    /// A service with authentication on (frozen as the node does at start) and a metrics sink
    /// that records which scopes were admitted.
    async fn auth_service() -> (
        TupleSpaceServiceImpl,
        Arc<crate::metrics_service::RecordingMetricsAccess>,
    ) {
        let metrics = Arc::new(crate::metrics_service::RecordingMetricsAccess::default());
        let sl = Arc::new(ServiceLocatorImpl::new());
        sl.freeze_auth_disabled(false).unwrap();
        sl.register_security_config(plexspaces_proto::node::v1::SecurityConfig {
            disable_auth: false,
            ..Default::default()
        })
        .await.expect("valid security config");
        sl.register_tuplespace_factory(Arc::new(
            plexspaces_tuplespace::TupleSpaceFactory::in_memory(),
        ))
        .await;
        (TupleSpaceServiceImpl::new(sl, metrics.clone()), metrics)
    }

    #[tokio::test]
    async fn every_caller_reaches_a_space_only_inside_its_grant() {
        for caller in CALLERS.iter() {
            for case in [Case::Own, Case::Empty] {
                let (service, _) = auth_service().await;
                let result = service.write(request(caller, case, one_tuple())).await;
                let label = format!("{} / {case:?}", caller.name);
                assert_outcome(&label, result, caller.is_denied(case), &[Code::Ok]);
            }
        }
    }

    #[tokio::test]
    async fn a_header_naming_another_namespace_is_refused_when_the_grant_lacks_it() {
        for caller in CALLERS.iter() {
            let (service, _) = auth_service().await;
            let mut call = request(caller, Case::Own, one_tuple());
            call.metadata_mut()
                .insert("x-namespace", OTHER.parse().unwrap());
            let denied = matches!(caller.name, "restricted" | "no claim");
            assert_outcome(caller.name, service.write(call).await, denied, &[Code::Ok]);
        }
    }

    #[tokio::test]
    async fn a_refused_call_opens_no_space_and_admits_no_scope() {
        let (service, metrics) = auth_service().await;
        let restricted = &CALLERS[0];

        let refused = service
            .write(request(restricted, Case::Empty, one_tuple()))
            .await;

        assert_outcome("write", refused, true, &[]);
        assert!(metrics.admitted().is_empty());
    }
}

#[test]
fn read_options_outside_the_proto_bounds_or_not_implemented_are_refused() {
    use super::check_read_options;
    let check = |timeout: Option<i64>, blocking, txn: &str, spatial, max| {
        let timeout = timeout.map(|seconds| prost_types::Duration { seconds, nanos: 0 });
        check_read_options("r", timeout.as_ref(), blocking, txn, spatial, max)
    };
    assert_eq!(check(None, false, "", false, 0).unwrap(), 10_000);
    assert_eq!(check(Some(3600), false, "", false, 5).unwrap(), 5);
    for bad in [
        check(Some(3601), false, "", false, 1),
        check(Some(-1), false, "", false, 1),
        check(None, true, "", false, 1),
        check(None, false, "tx", false, 1),
        check(None, false, "", true, 1),
        check(None, false, "", false, -1),
        check(None, false, "", false, 10_001),
    ] {
        assert_eq!(bad.unwrap_err().code(), tonic::Code::InvalidArgument);
    }
    let long = "r".repeat(41);
    let refused = check_read_options(&long, None, false, "", false, 0).unwrap_err();
    assert!(refused.message().contains("request_id"), "{refused}");
}

#[tokio::test]
async fn read_honours_max_results_and_says_when_more_remain() {
    let service = make_test_service().await;
    let tuple = |n: i64| vec![proto_string("k"), proto_int(n)];
    service
        .write(as_tenant(
            write_req(vec![tuple(1), tuple(2), tuple(3)]),
            "t",
            "ns",
        ))
        .await
        .unwrap();
    let template = vec![proto_string("k"), proto_wildcard()];

    let page = service
        .read(as_tenant(read_req(template.clone(), 2, false), "t", "ns"))
        .await
        .unwrap()
        .into_inner();
    assert_eq!((page.tuples.len(), page.has_more), (2, true));
    let all = service
        .read(as_tenant(read_req(template.clone(), 0, false), "t", "ns"))
        .await
        .unwrap()
        .into_inner();
    assert_eq!((all.tuples.len(), all.has_more), (3, false));
    let status = service
        .read(as_tenant(read_req(template, 1, true), "t", "ns"))
        .await
        .unwrap_err();
    assert_eq!(
        status.code(),
        tonic::Code::InvalidArgument,
        "take belongs to Take"
    );
}

#[tokio::test]
async fn a_write_with_a_transaction_or_too_many_tuples_is_refused() {
    let service = make_test_service().await;
    let mut request = write_req(vec![vec![proto_string("k")]]);
    request.get_mut().transaction_id = "tx".to_string();
    let status = service
        .write(as_tenant(request, "t", "ns"))
        .await
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::InvalidArgument);

    let many = write_req(vec![vec![proto_string("k")]; 10_001]);
    let status = service.write(as_tenant(many, "t", "ns")).await.unwrap_err();
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
}
