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

//! Tests for the gRPC key-value service: store semantics pass through, and tenants stay apart.

use super::*;
use crate::service_locator::ServiceLocatorImpl;
use plexspaces_common::NO_AUTH_TENANT_ID;
use plexspaces_keyvalue::sql::SqlKVStore;
use plexspaces_proto::keyvalue::v1::KeyValuePair;
use tonic::Code;

async fn service() -> KeyValueServiceImpl {
    service_with_auth(false).await
}

async fn service_with_auth(enabled: bool) -> KeyValueServiceImpl {
    let locator = Arc::new(ServiceLocatorImpl::new());
    if enabled {
        // Frozen as the node does at start, so PLEXSPACES_DISABLE_AUTH set by another test of
        // this process cannot switch authentication off under this one.
        locator.freeze_auth_disabled(false).unwrap();
    }
    locator
        .register_security_config(plexspaces_proto::node::v1::SecurityConfig {
            disable_auth: !enabled,
            oidc: None,
            ..Default::default()
        })
        .await.expect("valid security config");
    let store = SqlKVStore::new_sqlite("sqlite::memory:").await.unwrap();
    locator.register_keyvalue_store(Arc::new(store)).await;
    KeyValueServiceImpl::new(locator)
}

/// Tags a request with the caller's tenant and namespace, as the auth interceptor would.
fn as_tenant<T>(body: T, tenant: &str, namespace: &str) -> Request<T> {
    let mut request = Request::new(body);
    request
        .metadata_mut()
        .insert("x-tenant-id", tenant.parse().unwrap());
    request
        .metadata_mut()
        .insert("x-namespace", namespace.parse().unwrap());
    request
}

async fn put(
    service: &KeyValueServiceImpl,
    tenant: &str,
    namespace: &str,
    key: &str,
    value: &[u8],
) {
    let request = PutRequest {
        key: key.into(),
        value: value.to_vec(),
        ..Default::default()
    };
    service
        .put(as_tenant(request, tenant, namespace))
        .await
        .unwrap();
}

async fn get(
    service: &KeyValueServiceImpl,
    tenant: &str,
    namespace: &str,
    key: &str,
) -> GetResponse {
    let request = GetRequest {
        key: key.into(),
        ..Default::default()
    };
    service
        .get(as_tenant(request, tenant, namespace))
        .await
        .unwrap()
        .into_inner()
}

#[tokio::test]
async fn crud_round_trips() {
    let service = service().await;
    put(&service, "t", "ns", "k", b"v").await;
    let found = get(&service, "t", "ns", "k").await;
    assert!(found.exists);
    assert_eq!(found.value, b"v");

    let exists = service
        .exists(as_tenant(
            ExistsRequest {
                key: "k".into(),
                ..Default::default()
            },
            "t",
            "ns",
        ))
        .await
        .unwrap()
        .into_inner();
    assert!(exists.exists);

    let delete = || {
        as_tenant(
            DeleteRequest {
                key: "k".into(),
                ..Default::default()
            },
            "t",
            "ns",
        )
    };
    service.delete(delete()).await.unwrap();
    service
        .delete(delete())
        .await
        .expect("deleting a missing key is idempotent");
    assert!(!get(&service, "t", "ns", "k").await.exists);
}

#[tokio::test]
async fn tenants_and_namespaces_are_isolated() {
    let service = service().await;
    put(&service, "alice", "ns", "k", b"alice").await;
    assert!(
        !get(&service, "bob", "ns", "k").await.exists,
        "tenant boundary"
    );
    assert!(
        !get(&service, "alice", "other", "k").await.exists,
        "namespace boundary"
    );
}

#[tokio::test]
async fn list_and_batches_use_the_store() {
    let service = service().await;
    let pairs = ["a1", "a2", "b1"]
        .iter()
        .map(|k| KeyValuePair {
            key: k.to_string(),
            value: k.as_bytes().to_vec(),
        })
        .collect();
    service
        .multi_put(as_tenant(
            MultiPutRequest {
                pairs,
                ..Default::default()
            },
            "t",
            "ns",
        ))
        .await
        .unwrap();

    let listed = service
        .list(as_tenant(
            ListRequest {
                prefix: "a".into(),
                ..Default::default()
            },
            "t",
            "ns",
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.keys, ["a1", "a2"]);

    let got = service
        .multi_get(as_tenant(
            MultiGetRequest {
                keys: vec!["b1".into(), "zz".into()],
                ..Default::default()
            },
            "t",
            "ns",
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(got.entries.len(), 2);
    assert!(got.entries[0].exists && !got.entries[1].exists);
    assert_eq!(got.entries[1].key, "zz");
}

#[tokio::test]
async fn ttl_cas_and_counters() {
    let service = service().await;
    let ttl = prost_types::Duration {
        seconds: 60,
        nanos: 0,
    };
    service
        .put_with_ttl(as_tenant(
            PutWithTtlRequest {
                key: "leased".into(),
                value: b"v".to_vec(),
                ttl: Some(ttl),
                ..Default::default()
            },
            "t",
            "ns",
        ))
        .await
        .unwrap();
    let remaining = service
        .get_ttl(as_tenant(
            GetTtlRequest {
                key: "leased".into(),
                ..Default::default()
            },
            "t",
            "ns",
        ))
        .await
        .unwrap()
        .into_inner();
    assert!(remaining.ttl.unwrap().seconds > 0);
    put(&service, "t", "ns", "forever", b"v").await;
    let permanent = service
        .get_ttl(as_tenant(
            GetTtlRequest {
                key: "forever".into(),
                ..Default::default()
            },
            "t",
            "ns",
        ))
        .await
        .unwrap()
        .into_inner();
    assert!(
        permanent.ttl.is_none(),
        "no ttl for a key that does not expire"
    );
    let missing = service
        .put_with_ttl(as_tenant(
            PutWithTtlRequest {
                key: "x".into(),
                value: vec![],
                ttl: None,
                ..Default::default()
            },
            "t",
            "ns",
        ))
        .await
        .unwrap_err();
    assert_eq!(missing.code(), Code::InvalidArgument);

    let claim = |expected: &[u8], new: &[u8]| {
        as_tenant(
            CasRequest {
                key: "slot".into(),
                expected_value: expected.to_vec(),
                new_value: new.to_vec(),
                ..Default::default()
            },
            "t",
            "ns",
        )
    };
    assert!(
        service
            .cas(claim(b"", b"one"))
            .await
            .unwrap()
            .into_inner()
            .success
    );
    assert!(
        !service
            .cas(claim(b"", b"two"))
            .await
            .unwrap()
            .into_inner()
            .success
    );
    assert!(
        service
            .cas(claim(b"one", b"two"))
            .await
            .unwrap()
            .into_inner()
            .success
    );

    let counter = |delta| IncrementRequest {
        key: "n".into(),
        delta,
        ..Default::default()
    };
    assert_eq!(
        service
            .increment(as_tenant(counter(5), "t", "ns"))
            .await
            .unwrap()
            .into_inner()
            .value,
        5
    );
    let down = DecrementRequest {
        key: "n".into(),
        delta: 2,
        ..Default::default()
    };
    assert_eq!(
        service
            .decrement(as_tenant(down, "t", "ns"))
            .await
            .unwrap()
            .into_inner()
            .value,
        3
    );
}

#[tokio::test]
async fn incrementing_a_non_counter_is_a_failed_precondition() {
    let service = service().await;
    put(&service, "t", "ns", "text", b"hello").await;
    let error = service
        .increment(as_tenant(
            IncrementRequest {
                key: "text".into(),
                delta: 1,
                ..Default::default()
            },
            "t",
            "ns",
        ))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);
}

#[tokio::test]
async fn missing_store_is_unavailable() {
    let locator = Arc::new(ServiceLocatorImpl::new());
    locator
        .register_security_config(plexspaces_proto::node::v1::SecurityConfig {
            disable_auth: true,
            oidc: None,
            ..Default::default()
        })
        .await.expect("valid security config");
    let error = KeyValueServiceImpl::new(locator)
        .get(as_tenant(
            GetRequest {
                key: "k".into(),
                ..Default::default()
            },
            "t",
            "ns",
        ))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::Unavailable);
}

#[tokio::test]
async fn requests_without_a_tenant_are_unauthenticated_unless_auth_is_disabled() {
    let tenantless_get = || {
        Request::new(GetRequest {
            key: "k".into(),
            ..Default::default()
        })
    };
    let enforcing = service_with_auth(true).await;
    assert_eq!(
        enforcing.get(tenantless_get()).await.unwrap_err().code(),
        Code::Unauthenticated
    );

    // With auth disabled a tenant-less request belongs to the no-auth tenant, not to "".
    let open = service().await;
    put(&open, NO_AUTH_TENANT_ID, "", "k", b"v").await;
    assert!(
        open.get(tenantless_get())
            .await
            .unwrap()
            .into_inner()
            .exists
    );
    assert!(
        !get(&open, "alice", "", "k").await.exists,
        "other tenants cannot see it"
    );
}

#[tokio::test]
async fn only_the_context_namespace_is_addressable() {
    let service = service().await;
    put(&service, "alice", "ns", "k", b"v").await;
    // The caller's own x-namespace decides; there is no body field to reach "ns" from "other".
    assert!(!get(&service, "alice", "other", "k").await.exists);
    assert!(get(&service, "alice", "ns", "k").await.exists);
}

#[tokio::test]
async fn invalid_requests_are_rejected_before_the_store() {
    let service = service().await;
    let invalid = |code: Code| assert_eq!(code, Code::InvalidArgument);

    let empty_key = GetRequest {
        key: String::new(),
        ..Default::default()
    };
    invalid(
        service
            .get(as_tenant(empty_key, "t", "ns"))
            .await
            .unwrap_err()
            .code(),
    );
    let long_key = PutRequest {
        key: "k".repeat(1025),
        ..Default::default()
    };
    invalid(
        service
            .put(as_tenant(long_key, "t", "ns"))
            .await
            .unwrap_err()
            .code(),
    );
    let long_id = GetRequest {
        key: "k".into(),
        request_id: "i".repeat(41),
        ..Default::default()
    };
    invalid(
        service
            .get(as_tenant(long_id, "t", "ns"))
            .await
            .unwrap_err()
            .code(),
    );

    for seconds in [0, -5, 2_592_001] {
        let ttl = Some(prost_types::Duration { seconds, nanos: 0 });
        let request = PutWithTtlRequest {
            key: "k".into(),
            ttl,
            ..Default::default()
        };
        invalid(
            service
                .put_with_ttl(as_tenant(request, "t", "ns"))
                .await
                .unwrap_err()
                .code(),
        );
    }

    let keys = |n: usize| (0..n).map(|i| i.to_string()).collect::<Vec<_>>();
    for n in [0, 1001] {
        let request = MultiGetRequest {
            keys: keys(n),
            ..Default::default()
        };
        invalid(
            service
                .multi_get(as_tenant(request, "t", "ns"))
                .await
                .unwrap_err()
                .code(),
        );
        let pairs = keys(n)
            .into_iter()
            .map(|key| KeyValuePair { key, value: vec![] })
            .collect();
        let request = MultiPutRequest {
            pairs,
            ..Default::default()
        };
        invalid(
            service
                .multi_put(as_tenant(request, "t", "ns"))
                .await
                .unwrap_err()
                .code(),
        );
    }
    let at_the_limit = MultiGetRequest {
        keys: keys(1000),
        ..Default::default()
    };
    assert_eq!(
        service
            .multi_get(as_tenant(at_the_limit, "t", "ns"))
            .await
            .unwrap()
            .into_inner()
            .entries
            .len(),
        1000
    );
}

#[tokio::test]
async fn decrementing_i64_min_is_out_of_range_and_overflow_is_a_failed_precondition() {
    let service = service().await;
    let decrement = DecrementRequest {
        key: "n".into(),
        delta: i64::MIN,
        ..Default::default()
    };
    let error = service
        .decrement(as_tenant(decrement, "t", "ns"))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::InvalidArgument);

    let up = |delta| {
        as_tenant(
            IncrementRequest {
                key: "max".into(),
                delta,
                ..Default::default()
            },
            "t",
            "ns",
        )
    };
    service.increment(up(i64::MAX)).await.unwrap();
    assert_eq!(
        service.increment(up(1)).await.unwrap_err().code(),
        Code::FailedPrecondition
    );
}

// ---- Namespace authorization: callers x namespace header ----

mod namespace_auth {
    use super::*;
    use plexspaces_actor::namespace_test_callers::{
        assert_outcome, denied_message, request, Case, CALLERS, OTHER,
    };

    fn put_of(key: &str) -> PutRequest {
        PutRequest {
            key: key.into(),
            value: b"v".to_vec(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn every_caller_reaches_the_store_only_inside_its_grant() {
        for caller in CALLERS.iter() {
            for case in [Case::Own, Case::Empty] {
                let service = service_with_auth(true).await;
                let result = service.put(request(caller, case, put_of("k"))).await;
                let label = format!("{} / {case:?}", caller.name);
                assert_outcome(&label, result, caller.is_denied(case), &[Code::Ok]);
            }
        }
    }

    #[tokio::test]
    async fn a_header_naming_another_namespace_is_refused_when_the_grant_lacks_it() {
        for caller in CALLERS.iter() {
            let service = service_with_auth(true).await;
            let mut call = request(caller, Case::Own, put_of("k"));
            call.metadata_mut()
                .insert("x-namespace", OTHER.parse().unwrap());
            let denied = matches!(caller.name, "restricted" | "no claim");
            assert_outcome(caller.name, service.put(call).await, denied, &[Code::Ok]);
        }
    }

    #[tokio::test]
    async fn a_refused_write_stores_nothing_and_every_read_rpc_is_covered() {
        let service = service_with_auth(true).await;
        let restricted = &CALLERS[0];
        let wildcard = &CALLERS[1];

        let refused = service
            .put(request(restricted, Case::Empty, put_of("k")))
            .await;
        assert_outcome("put", refused, true, &[]);
        let get = |caller| {
            request(
                caller,
                Case::Empty,
                GetRequest {
                    key: "k".into(),
                    ..Default::default()
                },
            )
        };
        assert!(
            !service
                .get(get(wildcard))
                .await
                .unwrap()
                .into_inner()
                .exists
        );

        // The chokepoint covers a read, a delete and a list alike, with the one fixed message.
        for status in [
            service.get(get(restricted)).await.unwrap_err(),
            service
                .delete(request(
                    restricted,
                    Case::Empty,
                    DeleteRequest {
                        key: "k".into(),
                        ..Default::default()
                    },
                ))
                .await
                .unwrap_err(),
            service
                .list(request(restricted, Case::Empty, ListRequest::default()))
                .await
                .unwrap_err(),
        ] {
            assert_eq!(
                (status.code(), status.message()),
                (Code::PermissionDenied, denied_message().as_str())
            );
        }
    }
}
