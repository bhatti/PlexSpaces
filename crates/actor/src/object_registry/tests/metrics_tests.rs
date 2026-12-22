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

//! `plexspaces_object_registry_operations_total` labels and outcomes.

use super::*;
use crate::object_registry::metrics::OPERATIONS_TOTAL;
use metrics_util::debugging::{DebugValue, DebuggingRecorder};
use std::collections::HashMap;
use std::future::Future;

/// Runs `scenario` on a current-thread runtime with a local recorder and returns the counter
/// values keyed by `operation/outcome`. Asserts that every series carries exactly the four
/// expected labels and the scenario's tenant and namespace.
fn recorded_operations(scenario: impl Future<Output = ()>) -> HashMap<String, u64> {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    ::metrics::with_local_recorder(&recorder, || runtime.block_on(scenario));

    let mut counts = HashMap::new();
    for (key, _, _, value) in snapshotter.snapshot().into_vec() {
        assert_eq!(key.key().name(), OPERATIONS_TOTAL);
        let labels: HashMap<_, _> = key
            .key()
            .labels()
            .map(|l| (l.key().to_string(), l.value().to_string()))
            .collect();
        assert_eq!(labels.len(), 4, "unexpected labels: {labels:?}");
        assert_eq!(labels["tenant_id"], "t1");
        assert_eq!(labels["namespace"], "ns1");
        let DebugValue::Counter(count) = value else {
            panic!("operations_total must be a counter");
        };
        counts.insert(
            format!("{}/{}", labels["operation"], labels["outcome"]),
            count,
        );
    }
    counts
}

fn ctx() -> RequestContext {
    RequestContext::new_without_auth("t1".to_string(), "ns1".to_string())
}

#[test]
fn register_and_lookup_are_counted_by_operation_and_outcome() {
    let counts = recorded_operations(async {
        let registry = new_registry().await;
        let ctx = ctx();
        let reg = create_test_registration("actor-1", ObjectType::ObjectTypeActor);
        registry.register(&ctx, reg).await.unwrap();
        for id in ["actor-1", "missing", "missing"] {
            registry
                .lookup(&ctx, ObjectType::ObjectTypeActor, id)
                .await
                .unwrap();
        }
    });

    assert_eq!(counts["register/ok"], 1);
    assert_eq!(counts["lookup/ok"], 1);
    assert_eq!(counts["lookup/not_found"], 2);
    assert_eq!(counts.len(), 3);
}

#[test]
fn rejected_and_failed_operations_have_their_own_outcomes() {
    let counts = recorded_operations(async {
        let registry = new_registry().await;
        let ctx = ctx();
        let invalid = ObjectRegistration::default();
        registry.register(&ctx, invalid).await.unwrap_err();
        registry
            .unregister(&ctx, ObjectType::ObjectTypeActor, "missing")
            .await
            .unwrap_err();
        registry
            .heartbeat(&ctx, ObjectType::ObjectTypeActor, "missing")
            .await
            .unwrap_err();
    });

    assert_eq!(counts["register/invalid_input"], 1);
    assert_eq!(counts["unregister/not_found"], 1);
    assert_eq!(counts["heartbeat/not_found"], 1);
}

#[test]
fn unique_alias_conflict_is_counted_once_as_conflict() {
    let counts = recorded_operations(async {
        let registry = new_registry().await;
        let ctx = ctx();
        let mut first = create_test_registration("actor-1", ObjectType::ObjectTypeActor);
        first.alias = "Counter:one:ns1:t1".to_string();
        let mut second = create_test_registration("actor-2", ObjectType::ObjectTypeActor);
        second.alias = first.alias.clone();

        registry
            .register_with_unique_alias(&ctx, first, true)
            .await
            .unwrap();
        let result = registry
            .register_with_unique_alias(&ctx, second, true)
            .await
            .unwrap();
        assert!(matches!(result, RegisterResult::AlreadyExists { .. }));
    });

    assert_eq!(counts["register_unique_alias/ok"], 1);
    assert_eq!(counts["register_unique_alias/conflict"], 1);
    assert!(
        !counts.keys().any(|k| k.starts_with("register/")),
        "unique-alias registration must not also count as a plain register: {counts:?}"
    );
}
