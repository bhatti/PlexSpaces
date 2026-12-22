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

//! Conformance scenarios for the `WorkflowStorage` contract, shared by every backend.
//!
//! ## Purpose
//! Each scenario takes a [`Harness`] (a storage behind `Arc<dyn WorkflowStorage>` plus the few
//! things only a backend can do, see [`StorageControl`]) and asserts the behaviour the trait
//! promises: the same errors, the same ordering, the same listings on SQLite, PostgreSQL and
//! DynamoDB. A backend runs them by implementing a harness and expanding
//! [`storage_scenarios!`] with its own test macro (the pattern of the blob crate's
//! `repository_scenarios`):
//! - `sqlite_conformance_tests.rs` always runs;
//! - `ddb_conformance_tests.rs` is `#[ignore]` and needs DynamoDB Local (`make test-aws-local`).
//!
//! ## Design decisions
//! - **Every scenario gets its own tenant** (`Harness::scope`), so scenarios can share the
//!   DynamoDB tables and run in parallel; a scan is always limited to that tenant.
//! - **Staleness is created by rewriting the stored heartbeat** through [`StorageControl`], never
//!   by waiting. The only clock read is the offset base of that rewrite, and the offsets are
//!   hundreds of seconds against a 300 s threshold.
//! - **Ids are opaque.** The SQL backend's step ids are plain ULIDs and DynamoDB's are
//!   `{execution_id}:{ulid}` (the key schema derives the item from the id); the scenarios
//!   compare ids only with each other.
//! - **Failure kinds are asserted**, never a bare `is_err()`.
//! - **The race scenarios (`tokio::join!` of two claims, or a beat and a claim) run on one
//!   serialised connection on SQLite** (the storage pool has one connection), so they prove the
//!   predicate of the conditional write, not parallel database transactions; real concurrency
//!   is only exercised on PostgreSQL and DynamoDB, where they have never been run.

use super::paged::{
    all_definitions, all_executions, all_stale, all_versions, collect, collect_after, full_history,
    pages,
};
use async_trait::async_trait;
use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_workflow::{
    make_step, make_workflow_definition, ClaimDecision, CursorPageRequest, ExecutionStatus,
    RecoveryScope, StepExecutionExt, StepStatus, StepType, WorkflowError, WorkflowExecution,
    WorkflowExecutionExt, WorkflowExecutionOutputExt, WorkflowStorage,
};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// What only a backend can do to its own stored data.
#[async_trait]
pub trait StorageControl: Send + Sync {
    /// Sets the last heartbeat of an execution to `seconds_ago` seconds before now.
    async fn backdate_heartbeat(&self, ctx: &RequestContext, execution_id: &str, seconds_ago: i64);

    /// Sets the last heartbeat of an execution to the absolute time `epoch_seconds`, so that
    /// several rows can be given the very same heartbeat second.
    async fn set_heartbeat(&self, ctx: &RequestContext, execution_id: &str, epoch_seconds: i64);

    /// Removes the heartbeat of an execution and sets its last update to `seconds_ago` seconds
    /// before now.
    async fn backdate_without_heartbeat(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        seconds_ago: i64,
    );

    /// Moves the last heartbeat and the `not_before` (if the execution has one) of an execution
    /// `seconds` into the past. SQL compares them with the DATABASE's clock, which no test clock
    /// reaches, so a scenario ages the stored values instead of waiting.
    async fn age_row(&self, ctx: &RequestContext, execution_id: &str, seconds: i64);

    /// The CREATION-TIME field of an execution listing token that sorts before every row, written
    /// as THIS backend's token carries it: the epoch integer `"0"` on SQLite and DynamoDB, a
    /// timestamp text (`"0001-01-01 00:00:00.000000"`, the earliest value PostgreSQL accepts) on
    /// PostgreSQL, which rejects `"0"`. A forged-token scenario that needs a valid position uses
    /// this and not a literal, so it is valid, and still moves the sweep, on every backend. (The
    /// stale scan's last-seen field is an epoch integer on every backend, `"0"`.)
    fn position_before_every_row(&self) -> String;

    /// Overwrites the stored output of a step execution with text that is not valid JSON, as a
    /// row damaged by hand or by another program would be.
    async fn corrupt_step_output(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        step_execution_id: &str,
    );
}

/// A storage under test and its backend controls.
pub struct Harness {
    /// The storage, as every consumer holds it.
    pub storage: Arc<dyn WorkflowStorage>,
    /// Backend-specific access to stored rows.
    pub control: Arc<dyn StorageControl>,
}

/// Seconds since the epoch; the base of the heartbeat offsets (see the module documentation).
pub fn epoch_now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// The threshold every scenario uses for "stale".
const THRESHOLD: u64 = 300;

/// The backoff a claim of these scenarios sets: longer than the threshold, so an execution that
/// is aged past the threshold is stale and still backed off, and aged past this it is both
/// stale and free.
const BACKOFF: u64 = 600;

/// The decision of a takeover of an execution that was taken over `attempts` times before.
fn resume_after(attempts: u32) -> ClaimDecision<'static> {
    ClaimDecision::Resume {
        expected_attempts: attempts,
        retry_delay_secs: BACKOFF,
    }
}

/// The decision of the first takeover of an execution.
fn first_resume() -> ClaimDecision<'static> {
    resume_after(0)
}

fn pending() -> ExecutionStatus {
    ExecutionStatus::ExecutionStatusPending
}

fn running() -> ExecutionStatus {
    ExecutionStatus::ExecutionStatusRunning
}

fn completed() -> ExecutionStatus {
    ExecutionStatus::ExecutionStatusCompleted
}

fn recovery() -> RecoveryScope {
    RecoveryScope::from_system_context(&RequestContext::system_admin()).unwrap()
}

/// Asserts that `result` failed with the error matched by `kind`.
macro_rules! assert_error {
    ($result:expr, $kind:pat, $what:expr) => {
        match $result.err() {
            Some($kind) => {}
            other => panic!("{}: expected {}, got {:?}", $what, stringify!($kind), other),
        }
    };
}

impl Harness {
    /// A tenant and namespace no other scenario uses.
    pub fn scope(&self) -> RequestContext {
        RequestContext::new_without_auth(format!("tenant-{}", ulid::Ulid::new()), "ns".to_string())
    }

    /// The same tenant as `ctx`, another namespace.
    fn sibling_namespace(&self, ctx: &RequestContext) -> RequestContext {
        RequestContext::new_without_auth(ctx.tenant_id().to_string(), "other-ns".to_string())
    }

    /// Saves definition `id` at `version` named `name`.
    async fn define(&self, ctx: &RequestContext, id: &str, version: &str, name: &str) {
        let definition = make_workflow_definition(id, name, version, vec![]);
        self.storage
            .save_definition(ctx, &definition)
            .await
            .unwrap();
    }

    /// Creates a PENDING execution of `wf` 1.0 (saving the definition), owned by `node`.
    async fn execution(&self, ctx: &RequestContext, node: Option<&str>) -> String {
        self.define(ctx, "wf", "1.0", "Workflow").await;
        self.storage
            .create_execution_with_node(ctx, "wf", "1.0", json!({}), HashMap::new(), node)
            .await
            .unwrap()
    }

    /// Like [`Self::execution`], then moves it to RUNNING.
    async fn running_execution(&self, ctx: &RequestContext, node: Option<&str>) -> String {
        let id = self.execution(ctx, node).await;
        self.storage
            .update_execution_status(ctx, &id, running())
            .await
            .unwrap();
        id
    }

    /// The stale scan restricted to `ctx`'s scope.
    ///
    /// On DynamoDB the scan reads the recovery index, which is eventually consistent, right
    /// after a control write or a claim. The suite does not wait for the index (no sleeps or
    /// polling): it assumes DynamoDB Local, whose indexes are updated within the write, and so
    /// asserts an exact result immediately. Against the real service a scenario here could
    /// read a stale index; that is not a supported way to run this suite, and the assumption
    /// itself is unverified until the suite has been run against DynamoDB Local.
    async fn stale(
        &self,
        ctx: &RequestContext,
        threshold: u64,
        statuses: Vec<ExecutionStatus>,
    ) -> Vec<(RequestContext, WorkflowExecution)> {
        let scope = Some((ctx.tenant_id(), ctx.namespace()));
        all_stale(&*self.storage, &recovery(), scope, threshold, statuses)
            .await
            .unwrap()
    }
}

fn ids_of(executions: &[WorkflowExecution]) -> Vec<String> {
    executions.iter().map(|e| e.execution_id.clone()).collect()
}

// ============================================================================
// Scope and key validation
// ============================================================================

/// An empty tenant or namespace, or one containing `#`, is `PermissionDenied` from every
/// method, on every backend.
pub async fn unusable_scopes_are_refused_by_every_method(h: Harness) {
    let s = &*h.storage;
    let definition = make_workflow_definition("wf", "Flow", "1.0", vec![]);
    let scopes = [
        ("", "ns"),
        ("t", ""),
        ("a#b", "ns"),
        ("t", "n#s"),
        ("#", "#"),
    ];
    for (tenant, namespace) in scopes {
        let ctx = RequestContext::new_without_auth(tenant.to_string(), namespace.to_string());
        let at = format!("scope {tenant:?}/{namespace:?}");
        let denied = |call: &str| format!("{call} with {at}");
        assert_error!(
            s.save_definition(&ctx, &definition).await,
            WorkflowError::PermissionDenied,
            denied("save_definition")
        );
        assert_error!(
            s.get_definition(&ctx, "wf", "1.0").await,
            WorkflowError::PermissionDenied,
            denied("get_definition")
        );
        assert_error!(
            s.list_definition_versions(&ctx, "wf", CursorPageRequest::first(10))
                .await,
            WorkflowError::PermissionDenied,
            denied("list_definition_versions")
        );
        assert_error!(
            s.list_definitions(&ctx, None, CursorPageRequest::first(10))
                .await,
            WorkflowError::PermissionDenied,
            denied("list_definitions")
        );
        assert_error!(
            s.delete_definition(&ctx, "wf", "1.0").await,
            WorkflowError::PermissionDenied,
            denied("delete_definition")
        );
        assert_error!(
            s.create_execution(&ctx, "wf", "1.0", json!({}), HashMap::new())
                .await,
            WorkflowError::PermissionDenied,
            denied("create_execution")
        );
        assert_error!(
            s.get_execution(&ctx, "e").await,
            WorkflowError::PermissionDenied,
            denied("get_execution")
        );
        assert_error!(
            s.update_execution_status(&ctx, "e", running()).await,
            WorkflowError::PermissionDenied,
            denied("update_execution_status")
        );
        assert_error!(
            s.update_execution_output(&ctx, "e", json!({})).await,
            WorkflowError::PermissionDenied,
            denied("update_execution_output")
        );
        assert_error!(
            s.update_heartbeat(&ctx, "e", "n").await,
            WorkflowError::PermissionDenied,
            denied("update_heartbeat")
        );
        assert_error!(
            s.release_ownership(&ctx, "n").await,
            WorkflowError::PermissionDenied,
            denied("release_ownership")
        );
        assert_error!(
            s.create_step_execution(&ctx, "e", "s", json!({})).await,
            WorkflowError::PermissionDenied,
            denied("create_step_execution")
        );
        assert_error!(
            s.get_step_execution(&ctx, "e:s").await,
            WorkflowError::PermissionDenied,
            denied("get_step_execution")
        );
        assert_error!(
            s.complete_step_execution(&ctx, "e:s", StepStatus::StepStatusCompleted, None, None)
                .await,
            WorkflowError::PermissionDenied,
            denied("complete_step_execution")
        );
        assert_error!(
            s.get_step_execution_history(&ctx, "e", CursorPageRequest::first(10))
                .await,
            WorkflowError::PermissionDenied,
            denied("get_step_execution_history")
        );
        assert_error!(
            s.send_signal(&ctx, "e", "go", json!({})).await,
            WorkflowError::PermissionDenied,
            denied("send_signal")
        );
        assert_error!(
            s.check_signal(&ctx, "e", "go").await,
            WorkflowError::PermissionDenied,
            denied("check_signal")
        );
        assert_error!(
            s.list_executions_by_status(
                &ctx,
                vec![pending()],
                None,
                None,
                CursorPageRequest::first(10)
            )
            .await,
            WorkflowError::PermissionDenied,
            denied("list_executions_by_status")
        );
        assert_error!(
            s.claim_stale_execution(&ctx, "e", "n", THRESHOLD, first_resume())
                .await,
            WorkflowError::PermissionDenied,
            denied("claim_stale_execution")
        );
        let filtered = s
            .list_stale_executions(
                &recovery(),
                Some((tenant, namespace)),
                THRESHOLD,
                vec![running()],
                CursorPageRequest::first(10),
            )
            .await;
        assert_error!(
            filtered,
            WorkflowError::PermissionDenied,
            denied("list_stale_executions filter")
        );
    }
    // Nothing was written by any of the refused calls
    let ctx = h.scope();
    assert!(all_definitions(s, &ctx, None).await.unwrap().is_empty());
}

/// A definition id or version that is empty or contains `#` is `InvalidDefinition` from every
/// method that takes one (a delete may leave the version empty: it means every version).
pub async fn unusable_definition_keys_are_invalid_definitions(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    h.define(&ctx, "wf", "1.0", "Workflow").await;
    // Decision: no byte below `#` (control characters, space, `!`, `"`) in an
    // id or a version, so the DynamoDB key order equals the SQL byte order by construction
    let bad = [
        ("", "1.0"),
        ("wf", ""),
        ("a#b", "1.0"),
        ("wf", "1#0"),
        ("#", "#"),
        ("a", "1 0"),
        ("a b", "1.0"),
        ("a!", "1.0"),
        ("a\"b", "1.0"),
        ("wf", "1!"),
        ("wf", "1\"0"),
        ("a\0b", "1.0"),
        ("wf", "1\0"),
        ("tab\there", "1.0"),
        ("wf", "new\nline"),
        ("bell\u{7}", "1.0"),
        ("\u{1f}", "1.0"),
    ];
    for (id, version) in bad {
        let at = format!("id {id:?} version {version:?}");
        let definition = make_workflow_definition(id, "Flow", version, vec![]);
        assert_error!(
            s.save_definition(&ctx, &definition).await,
            WorkflowError::InvalidDefinition(_),
            format!("save_definition {at}")
        );
        assert_error!(
            s.get_definition(&ctx, id, version).await,
            WorkflowError::InvalidDefinition(_),
            format!("get_definition {at}")
        );
        let created = s
            .create_execution(&ctx, id, version, json!({}), HashMap::new())
            .await;
        assert_error!(
            created,
            WorkflowError::InvalidDefinition(_),
            format!("create_execution {at}")
        );
    }
    for id in ["", "a#b", "#", "a b", "a!", "a\"b", "a\0b", "a\tb", "a\nb"] {
        let at = format!("id {id:?}");
        assert_error!(
            s.list_definition_versions(&ctx, id, CursorPageRequest::first(10))
                .await,
            WorkflowError::InvalidDefinition(_),
            format!("list_definition_versions {at}")
        );
        // The definition filter of an execution listing is an id as well (an empty filter is
        // not applied, so only the non-empty ids are tried)
        if !id.is_empty() {
            let listed = s
                .list_executions_by_status(
                    &ctx,
                    vec![pending()],
                    None,
                    Some(id),
                    CursorPageRequest::first(10),
                )
                .await;
            assert_error!(
                listed,
                WorkflowError::InvalidDefinition(_),
                format!("list_executions_by_status filter {at}")
            );
        }
        assert_error!(
            s.delete_definition(&ctx, id, "1.0").await,
            WorkflowError::InvalidDefinition(_),
            format!("delete_definition {at}")
        );
        assert_error!(
            s.delete_definition(&ctx, id, "").await,
            WorkflowError::InvalidDefinition(_),
            format!("delete_definition all versions {at}")
        );
    }
    for version in ["1#0", "1 0", "1!", "1\"", "1\0", "1\t"] {
        let deleted = s.delete_definition(&ctx, "wf", version).await;
        assert_error!(
            deleted,
            WorkflowError::InvalidDefinition(_),
            format!("delete_definition with version {version:?}")
        );
    }
    // The refused calls changed nothing, and a missing but well-formed key is NotFound
    assert_eq!(all_definitions(s, &ctx, None).await.unwrap().len(), 1);
    assert_error!(
        s.get_definition(&ctx, "missing", "1.0").await,
        WorkflowError::NotFound(_),
        "get_definition of a missing definition"
    );
    let missing = s
        .create_execution(&ctx, "missing", "1.0", json!({}), HashMap::new())
        .await;
    assert_error!(
        missing,
        WorkflowError::NotFound(_),
        "create_execution of a missing definition"
    );
    assert!(all_versions(s, &ctx, "missing").await.unwrap().is_empty());
}

// ============================================================================
// Definitions
// ============================================================================

/// The same id and version in two scopes are two definitions; a save of an existing key
/// replaces it; a delete removes one version or all of them and never touches another scope.
pub async fn definitions_are_scoped_versioned_and_replaced_by_save(h: Harness) {
    let s = &*h.storage;
    let (a, b) = (h.scope(), h.scope());
    h.define(&a, "wf", "1.0", "Alpha flow").await;
    h.define(&a, "wf", "2.0", "Alpha flow v2").await;
    h.define(&b, "wf", "1.0", "Beta flow").await;

    assert_eq!(
        s.get_definition(&a, "wf", "1.0").await.unwrap().name,
        "Alpha flow"
    );
    assert_eq!(
        s.get_definition(&b, "wf", "1.0").await.unwrap().name,
        "Beta flow"
    );
    assert_error!(
        s.get_definition(&b, "wf", "2.0").await,
        WorkflowError::NotFound(_),
        "tenant B reading A's version"
    );
    let other_namespace = h.sibling_namespace(&a);
    assert_error!(
        s.get_definition(&other_namespace, "wf", "1.0").await,
        WorkflowError::NotFound(_),
        "another namespace"
    );

    h.define(&a, "wf", "1.0", "Alpha flow renamed").await;
    assert_eq!(
        s.get_definition(&a, "wf", "1.0").await.unwrap().name,
        "Alpha flow renamed"
    );
    assert_eq!(all_definitions(s, &a, None).await.unwrap().len(), 2);

    // Versions come back in byte order on every backend
    let versions = all_versions(s, &a, "wf").await.unwrap();
    assert_eq!(versions, vec!["1.0".to_string(), "2.0".to_string()]);
    assert_eq!(
        all_versions(s, &b, "wf").await.unwrap(),
        vec!["1.0".to_string()]
    );

    s.delete_definition(&a, "wf", "1.0").await.unwrap();
    assert_error!(
        s.get_definition(&a, "wf", "1.0").await,
        WorkflowError::NotFound(_),
        "deleted version"
    );
    assert!(s.get_definition(&a, "wf", "2.0").await.is_ok());
    s.delete_definition(&a, "wf", "").await.unwrap();
    assert!(all_versions(s, &a, "wf").await.unwrap().is_empty());
    // Deleting what is not there is not an error, and B's definition is untouched
    s.delete_definition(&a, "wf", "").await.unwrap();
    assert!(s.get_definition(&b, "wf", "1.0").await.is_ok());
}

/// A definition that executions reference cannot be deleted: `InvalidDefinition` naming the
/// version, nothing deleted (also for "every version"); other scopes' executions do not block.
pub async fn deleting_a_referenced_definition_is_refused_and_deletes_nothing(h: Harness) {
    let s = &*h.storage;
    let (a, b) = (h.scope(), h.scope());
    h.define(&a, "wf", "1.0", "Workflow").await;
    h.define(&a, "wf", "2.0", "Workflow v2").await;
    s.create_execution(&a, "wf", "1.0", json!({}), HashMap::new())
        .await
        .unwrap();

    let one = s.delete_definition(&a, "wf", "1.0").await;
    let message = match one.err() {
        Some(WorkflowError::InvalidDefinition(message)) => message,
        other => panic!("deleting a referenced version: expected InvalidDefinition, got {other:?}"),
    };
    assert!(message.contains("wf:1.0"), "{message}");
    // Refusing "every version" because one is referenced leaves the unreferenced one alone
    let all = s.delete_definition(&a, "wf", "").await;
    assert_error!(
        all,
        WorkflowError::InvalidDefinition(_),
        "deleting every version of a referenced definition"
    );
    assert!(s.get_definition(&a, "wf", "1.0").await.is_ok());
    assert!(s.get_definition(&a, "wf", "2.0").await.is_ok());

    s.delete_definition(&a, "wf", "2.0").await.unwrap();
    assert_error!(
        s.get_definition(&a, "wf", "2.0").await,
        WorkflowError::NotFound(_),
        "deleted unreferenced version"
    );

    // An execution of tenant B's identically named definition does not reference A's
    h.define(&a, "solo", "1.0", "Solo").await;
    h.define(&b, "solo", "1.0", "Solo").await;
    s.create_execution(&b, "solo", "1.0", json!({}), HashMap::new())
        .await
        .unwrap();
    s.delete_definition(&a, "solo", "1.0").await.unwrap();
    assert!(s.get_definition(&b, "solo", "1.0").await.is_ok());
}

/// The name prefix of `list_definitions` is literal and case-sensitive, and the result is
/// ordered by id, then version, in byte order.
pub async fn definition_prefix_is_literal_and_case_sensitive_and_ordered(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let named = [
        ("id-1", "Alpha"),
        ("id-2", "alpha"),
        ("id-3", "a%b"),
        ("id-4", "a_b"),
        ("id-5", "axb"),
        ("id-6", "100% done"),
        ("id-7", "école"),
        ("id-8", "a\\b"),
    ];
    for (id, name) in named {
        h.define(&ctx, id, "1.0", name).await;
    }
    let names = |definitions: Vec<_>| -> Vec<String> {
        let mut names: Vec<String> = definitions
            .into_iter()
            .map(|d: plexspaces_workflow::WorkflowDefinition| d.name)
            .collect();
        names.sort();
        names
    };
    let expect = [
        (Some("Al"), vec!["Alpha"]),
        (Some("al"), vec!["alpha"]),
        (Some("a%"), vec!["a%b"]),
        (Some("a_"), vec!["a_b"]),
        (Some("a\\"), vec!["a\\b"]),
        (Some("%"), vec![]),
        (Some("_"), vec![]),
        (Some("100%"), vec!["100% done"]),
        (Some("é"), vec!["école"]),
        (Some("É"), vec![]),
        (Some("zzz"), vec![]),
    ];
    for (prefix, want) in expect {
        let found = all_definitions(s, &ctx, prefix).await.unwrap();
        assert_eq!(names(found), want, "prefix {prefix:?}");
    }
    assert_eq!(
        all_definitions(s, &ctx, Some("")).await.unwrap().len(),
        named.len()
    );
    assert_eq!(
        all_definitions(s, &ctx, None).await.unwrap().len(),
        named.len()
    );

    // Ordered by (id, version), whatever the order of saving
    let ordered = h.scope();
    for (id, version) in [("m", "2"), ("z", "1"), ("m", "10"), ("a", "1"), ("m", "1")] {
        h.define(&ordered, id, version, "Flow").await;
    }
    let listed: Vec<(String, String)> = all_definitions(s, &ordered, None)
        .await
        .unwrap()
        .into_iter()
        .map(|d| (d.id, d.version))
        .collect();
    let expected: Vec<(String, String)> =
        [("a", "1"), ("m", "1"), ("m", "10"), ("m", "2"), ("z", "1")]
            .into_iter()
            .map(|(id, version)| (id.to_string(), version.to_string()))
            .collect();
    assert_eq!(listed, expected);
}

// ============================================================================
// Executions
// ============================================================================

/// Input, output, status and the timestamps a status implies round trip.
pub async fn execution_state_round_trips(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    h.define(&ctx, "wf", "1.0", "Workflow").await;
    let input = json!({"who": "alice", "urgent": true});
    let id = s
        .create_execution_with_node(
            &ctx,
            "wf",
            "1.0",
            input.clone(),
            HashMap::new(),
            Some("node-1"),
        )
        .await
        .unwrap();

    let created = s.get_execution(&ctx, &id).await.unwrap();
    assert_eq!(created.execution_status(), pending());
    assert_eq!(created.input_value(), Some(input));
    assert_eq!(
        (
            created.definition_id.as_str(),
            created.definition_version.as_str()
        ),
        ("wf", "1.0")
    );
    assert_eq!(created.node_id, "node-1");
    assert!(
        created.last_heartbeat.is_some(),
        "the heartbeat starts at creation"
    );
    assert!(created.output_value().is_none());

    s.update_execution_status(&ctx, &id, running())
        .await
        .unwrap();
    s.update_execution_output(&ctx, &id, json!({"answer": "yes"}))
        .await
        .unwrap();
    s.update_execution_status(&ctx, &id, completed())
        .await
        .unwrap();
    let done = s.get_execution(&ctx, &id).await.unwrap();
    assert_eq!(done.execution_status(), completed());
    assert_eq!(done.output_value(), Some(json!({"answer": "yes"})));
    assert_error!(
        s.get_execution(&ctx, "missing").await,
        WorkflowError::NotFound(_),
        "get_execution of a missing execution"
    );
}

/// Labels given at creation are stored and returned by every read: a get, a status listing and
/// the stale scan; an execution without labels has an empty map.
pub async fn labels_are_stored_and_returned_by_every_read(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    h.define(&ctx, "wf", "1.0", "Workflow").await;
    let labels: HashMap<String, String> = [("team", "payments"), ("env", "prod"), ("a b", "c=d")]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let labelled = s
        .create_execution(&ctx, "wf", "1.0", json!({}), labels.clone())
        .await
        .unwrap();
    let plain = s
        .create_execution(&ctx, "wf", "1.0", json!({}), HashMap::new())
        .await
        .unwrap();

    assert_eq!(
        s.get_execution(&ctx, &labelled).await.unwrap().labels,
        labels
    );
    assert!(s
        .get_execution(&ctx, &plain)
        .await
        .unwrap()
        .labels
        .is_empty());

    let listed = all_executions(s, &ctx, vec![pending()], None)
        .await
        .unwrap();
    let by_id: HashMap<String, HashMap<String, String>> = listed
        .into_iter()
        .map(|e| (e.execution_id, e.labels))
        .collect();
    assert_eq!(by_id.get(&labelled), Some(&labels));
    assert_eq!(by_id.get(&plain), Some(&HashMap::new()));

    h.control.backdate_heartbeat(&ctx, &labelled, 1000).await;
    let stale = h.stale(&ctx, THRESHOLD, vec![pending()]).await;
    assert_eq!(stale.len(), 1);
    assert_eq!(stale[0].1.labels, labels);
}

/// Status and output writes with an expected version succeed once per version; a stale
/// version is `ConcurrentUpdate`; a missing or foreign execution is `NotFound` either way.
pub async fn optimistic_version_checks_report_conflicts(h: Harness) {
    let s = &*h.storage;
    let (ctx, foreign) = (h.scope(), h.scope());
    let id = h.execution(&ctx, None).await;

    s.update_execution_status_with_version(&ctx, &id, running(), Some(1))
        .await
        .unwrap();
    let stale_status = s
        .update_execution_status_with_version(&ctx, &id, completed(), Some(1))
        .await;
    assert_error!(
        stale_status,
        WorkflowError::ConcurrentUpdate(_),
        "status with a stale version"
    );
    let stale_output = s
        .update_execution_output_with_version(&ctx, &id, json!({"x": "y"}), Some(1))
        .await;
    assert_error!(
        stale_output,
        WorkflowError::ConcurrentUpdate(_),
        "output with a stale version"
    );
    s.update_execution_output_with_version(&ctx, &id, json!({"x": "y"}), Some(2))
        .await
        .unwrap();
    s.update_execution_status_with_version(&ctx, &id, completed(), Some(3))
        .await
        .unwrap();
    assert_eq!(
        s.get_execution(&ctx, &id).await.unwrap().execution_status(),
        completed()
    );
    // The failed writes changed nothing
    assert_eq!(
        s.get_execution(&ctx, &id).await.unwrap().output_value(),
        Some(json!({"x": "y"}))
    );

    for (scope, target, what) in [
        (&ctx, "missing", "missing"),
        (&foreign, id.as_str(), "foreign"),
    ] {
        for expected in [None, Some(1)] {
            let status = s
                .update_execution_status_with_version(scope, target, running(), expected)
                .await;
            assert_error!(
                status,
                WorkflowError::NotFound(_),
                format!("status of a {what} execution, version {expected:?}")
            );
            let output = s
                .update_execution_output_with_version(scope, target, json!({}), expected)
                .await;
            assert_error!(
                output,
                WorkflowError::NotFound(_),
                format!("output of a {what} execution, version {expected:?}")
            );
        }
    }
}

/// A heartbeat by the owner succeeds; by another node, or for an execution without an owner, it
/// is `ConcurrentUpdate`; a missing or foreign execution is `NotFound`.
pub async fn heartbeats_are_accepted_from_the_owner_only(h: Harness) {
    let s = &*h.storage;
    let (ctx, foreign) = (h.scope(), h.scope());
    let owned = h.execution(&ctx, Some("node-1")).await;
    let unowned = h.execution(&ctx, None).await;

    s.update_heartbeat(&ctx, &owned, "node-1").await.unwrap();
    assert_error!(
        s.update_heartbeat(&ctx, &owned, "node-2").await,
        WorkflowError::ConcurrentUpdate(_),
        "heartbeat by another node"
    );
    assert_error!(
        s.update_heartbeat(&ctx, &unowned, "node-1").await,
        WorkflowError::ConcurrentUpdate(_),
        "heartbeat for an execution without an owner"
    );
    assert_error!(
        s.update_heartbeat(&ctx, "missing", "node-1").await,
        WorkflowError::NotFound(_),
        "heartbeat for a missing execution"
    );
    assert_error!(
        s.update_heartbeat(&foreign, &owned, "node-1").await,
        WorkflowError::NotFound(_),
        "heartbeat for a foreign execution"
    );
}

/// A status listing is oldest first, lists a status given twice once, an empty status list as
/// nothing, and filters by owner (a node name that is a prefix of another, or contains `#`,
/// matches only itself); other scopes see nothing.
pub async fn status_listing_is_oldest_first_deduplicated_and_filtered_by_node(h: Harness) {
    let s = &*h.storage;
    let (ctx, foreign) = (h.scope(), h.scope());
    let mut created = Vec::new();
    for _ in 0..6 {
        created.push(h.execution(&ctx, None).await);
    }
    let listed = all_executions(s, &ctx, vec![pending()], None)
        .await
        .unwrap();
    assert_eq!(
        ids_of(&listed),
        created,
        "oldest first, creation order within a second"
    );
    let twice = all_executions(s, &ctx, vec![pending(), pending()], None)
        .await
        .unwrap();
    assert_eq!(
        ids_of(&twice),
        created,
        "a status listed twice is listed once"
    );
    assert!(all_executions(s, &ctx, vec![], None)
        .await
        .unwrap()
        .is_empty());
    assert!(
        all_executions(s, &foreign, vec![pending(), running()], None)
            .await
            .unwrap()
            .is_empty()
    );

    let nodes = h.scope();
    let on_n = h.execution(&nodes, Some("n")).await;
    let on_n2 = h.execution(&nodes, Some("n-2")).await;
    let on_hash = h.execution(&nodes, Some("n#x")).await;
    let ownerless = h.execution(&nodes, None).await;
    let also_on_n = h.execution(&nodes, Some("n")).await;
    let on = |node: &'static str, statuses: Vec<ExecutionStatus>| {
        let (storage, nodes) = (h.storage.clone(), nodes.clone());
        async move {
            ids_of(
                &all_executions(&*storage, &nodes, statuses, Some(node))
                    .await
                    .unwrap(),
            )
        }
    };
    assert_eq!(
        on("n", vec![pending()]).await,
        vec![on_n.clone(), also_on_n.clone()]
    );
    assert_eq!(on("n-2", vec![pending()]).await, vec![on_n2]);
    assert_eq!(on("n#x", vec![pending()]).await, vec![on_hash]);
    assert!(on("nobody", vec![pending()]).await.is_empty());
    assert!(on("n", vec![]).await.is_empty());

    s.update_execution_status(&nodes, &also_on_n, running())
        .await
        .unwrap();
    assert_eq!(on("n", vec![running()]).await, vec![also_on_n.clone()]);
    assert_eq!(
        on("n", vec![pending(), running(), running()]).await,
        vec![on_n, also_on_n.clone()]
    );
    let all_running = all_executions(s, &nodes, vec![running()], None)
        .await
        .unwrap();
    assert_eq!(ids_of(&all_running), vec![also_on_n]);
    let everything = all_executions(s, &nodes, vec![pending(), running()], None)
        .await
        .unwrap();
    assert!(everything.iter().any(|e| e.execution_id == ownerless));
}

/// Another tenant, or another namespace of the same tenant, sees nothing of a scope and
/// changes nothing in it.
pub async fn other_scopes_see_and_change_nothing(h: Harness) {
    let s = &*h.storage;
    let owner = h.scope();
    let id = h.running_execution(&owner, Some("node-1")).await;
    let step = s
        .create_step_execution(&owner, &id, "s1", json!({}))
        .await
        .unwrap();
    s.send_signal(&owner, &id, "go", json!({"n": 1}))
        .await
        .unwrap();

    let other_tenant = h.scope();
    let other_namespace = h.sibling_namespace(&owner);
    for intruder in [&other_tenant, &other_namespace] {
        assert_error!(
            s.get_execution(intruder, &id).await,
            WorkflowError::NotFound(_),
            "get_execution"
        );
        assert_error!(
            s.update_execution_status(intruder, &id, completed()).await,
            WorkflowError::NotFound(_),
            "update_execution_status"
        );
        assert_error!(
            s.update_execution_output(intruder, &id, json!({})).await,
            WorkflowError::NotFound(_),
            "update_execution_output"
        );
        assert_error!(
            s.update_heartbeat(intruder, &id, "node-1").await,
            WorkflowError::NotFound(_),
            "update_heartbeat"
        );
        assert_error!(
            s.claim_stale_execution(intruder, &id, "node-9", THRESHOLD, first_resume())
                .await,
            WorkflowError::NotFound(_),
            "claim_stale_execution"
        );
        assert_error!(
            s.get_step_execution(intruder, &step).await,
            WorkflowError::NotFound(_),
            "get_step_execution"
        );
        let completion = s
            .complete_step_execution(intruder, &step, StepStatus::StepStatusCompleted, None, None)
            .await;
        assert_error!(
            completion,
            WorkflowError::NotFound(_),
            "complete_step_execution"
        );
        assert_error!(
            s.create_step_execution(intruder, &id, "s2", json!({}))
                .await,
            WorkflowError::NotFound(_),
            "create_step_execution"
        );
        assert_error!(
            full_history(s, intruder, &id).await,
            WorkflowError::NotFound(_),
            "get_step_execution_history"
        );
        assert_error!(
            s.send_signal(intruder, &id, "go", json!({})).await,
            WorkflowError::NotFound(_),
            "send_signal"
        );
        assert_error!(
            s.check_signal(intruder, &id, "go").await,
            WorkflowError::NotFound(_),
            "check_signal"
        );
        let created = s
            .create_execution(intruder, "wf", "1.0", json!({}), HashMap::new())
            .await;
        assert_error!(
            created,
            WorkflowError::NotFound(_),
            "create_execution of another scope's definition"
        );
        assert!(
            all_executions(s, intruder, vec![pending(), running()], None)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(all_executions(s, intruder, vec![running()], Some("node-1"))
            .await
            .unwrap()
            .is_empty());
        assert!(all_definitions(s, intruder, None).await.unwrap().is_empty());
        assert!(all_versions(s, intruder, "wf").await.unwrap().is_empty());
        assert_eq!(s.release_ownership(intruder, "node-1").await.unwrap(), 0);
    }

    // The owner's data is as it was left, and the signal was not consumed by the attempts
    let kept = s.get_execution(&owner, &id).await.unwrap();
    assert_eq!(kept.execution_status(), running());
    assert_eq!(kept.node_id, "node-1");
    assert_eq!(
        s.check_signal(&owner, &id, "go").await.unwrap(),
        Some(json!({"n": 1}))
    );
    assert_eq!(full_history(s, &owner, &id).await.unwrap().len(), 1);
}

// ============================================================================
// Steps and signals
// ============================================================================

/// Step history is ordered by start time, then step id: steps created in the same second come
/// back in creation order. Steps complete with their output or error, keep their attempt
/// number, and a missing execution or step is `NotFound`.
pub async fn step_history_keeps_creation_order_and_step_state(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let id = h.execution(&ctx, None).await;
    assert!(full_history(s, &ctx, &id).await.unwrap().is_empty());

    let mut created = Vec::new();
    for index in 0..12 {
        let input = json!({"i": index.to_string()});
        let step = s
            .create_step_execution(&ctx, &id, &format!("s{index}"), input)
            .await
            .unwrap();
        created.push(step);
    }
    assert_eq!(
        created.iter().collect::<HashSet<_>>().len(),
        12,
        "step ids are distinct"
    );
    let history = full_history(s, &ctx, &id).await.unwrap();
    let listed: Vec<String> = history
        .iter()
        .map(|step| step.step_execution_id.clone())
        .collect();
    assert_eq!(listed, created);
    let step_ids: Vec<&str> = history.iter().map(|step| step.step_id.as_str()).collect();
    assert_eq!(
        step_ids,
        (0..12).map(|i| format!("s{i}")).collect::<Vec<_>>()
    );
    assert!(history
        .iter()
        .all(|step| step.attempt == 1 && step.step_status() == StepStatus::StepStatusRunning));

    let completion = s
        .complete_step_execution(
            &ctx,
            &created[0],
            StepStatus::StepStatusCompleted,
            Some(json!({"ok": "yes"})),
            None,
        )
        .await;
    completion.unwrap();
    s.complete_step_execution(
        &ctx,
        &created[1],
        StepStatus::StepStatusFailed,
        None,
        Some("boom".to_string()),
    )
    .await
    .unwrap();
    let first = s.get_step_execution(&ctx, &created[0]).await.unwrap();
    assert_eq!(first.step_status(), StepStatus::StepStatusCompleted);
    assert_eq!(first.output_value(), Some(json!({"ok": "yes"})));
    let second = s.get_step_execution(&ctx, &created[1]).await.unwrap();
    assert_eq!(
        (second.step_status(), second.error.as_str()),
        (StepStatus::StepStatusFailed, "boom")
    );
    assert_eq!(first.input_value(), Some(json!({"i": "0"})));

    let retried = s
        .create_step_execution_with_attempt(&ctx, &id, "s0", json!({}), 3)
        .await
        .unwrap();
    assert_eq!(
        s.get_step_execution(&ctx, &retried).await.unwrap().attempt,
        3
    );
    assert_eq!(full_history(s, &ctx, &id).await.unwrap().len(), 13);

    assert_error!(
        full_history(s, &ctx, "missing").await,
        WorkflowError::NotFound(_),
        "history of a missing execution"
    );
    assert_error!(
        s.create_step_execution(&ctx, "missing", "s", json!({}))
            .await,
        WorkflowError::NotFound(_),
        "step of a missing execution"
    );
    assert_error!(
        s.get_step_execution(&ctx, "missing").await,
        WorkflowError::NotFound(_),
        "a missing step"
    );
    let completion = s
        .complete_step_execution(&ctx, "missing", StepStatus::StepStatusCompleted, None, None)
        .await;
    assert_error!(
        completion,
        WorkflowError::NotFound(_),
        "completing a missing step"
    );
}

/// Signals are consumed once each, oldest first, per name; names do not mix (`a` and `a#b`);
/// concurrent consumers receive distinct signals; a missing execution is `NotFound`.
pub async fn signals_are_consumed_once_in_arrival_order_per_name(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let id = h.execution(&ctx, None).await;

    for index in 0..8 {
        s.send_signal(&ctx, &id, "go", json!({"n": format!("{index}")}))
            .await
            .unwrap();
    }
    s.send_signal(&ctx, &id, "a#b", json!({"name": "hash"}))
        .await
        .unwrap();
    s.send_signal(&ctx, &id, "a%b", json!({"name": "percent"}))
        .await
        .unwrap();
    assert_eq!(
        s.check_signal(&ctx, &id, "a").await.unwrap(),
        None,
        "a is not a prefix match"
    );
    assert_eq!(
        s.check_signal(&ctx, &id, "a#b").await.unwrap(),
        Some(json!({"name": "hash"}))
    );
    assert_eq!(
        s.check_signal(&ctx, &id, "a%b").await.unwrap(),
        Some(json!({"name": "percent"}))
    );
    assert_eq!(s.check_signal(&ctx, &id, "a#b").await.unwrap(), None);

    for index in 0..6 {
        let received = s.check_signal(&ctx, &id, "go").await.unwrap();
        assert_eq!(
            received,
            Some(json!({"n": format!("{index}")})),
            "signal {index}"
        );
    }
    // The last two go to two consumers at once: one each, no duplicate
    let (first, second) = tokio::join!(
        s.check_signal(&ctx, &id, "go"),
        s.check_signal(&ctx, &id, "go")
    );
    let mut received: Vec<String> = [first.unwrap(), second.unwrap()]
        .into_iter()
        .map(|payload| {
            payload
                .expect("both consumers receive a signal")
                .to_string()
        })
        .collect();
    received.sort();
    assert_eq!(
        received,
        vec![json!({"n": "6"}).to_string(), json!({"n": "7"}).to_string()]
    );
    assert_eq!(s.check_signal(&ctx, &id, "go").await.unwrap(), None);

    assert_error!(
        s.send_signal(&ctx, "missing", "go", json!({})).await,
        WorkflowError::NotFound(_),
        "signal to a missing execution"
    );
    assert_error!(
        s.check_signal(&ctx, "missing", "go").await,
        WorkflowError::NotFound(_),
        "check on a missing execution"
    );
}

// ============================================================================
// Recovery
// ============================================================================

/// The stale scan returns PENDING and RUNNING executions only, each once however the statuses
/// are listed, longest silent first, each with the scope of its own; fresh executions and an
/// empty or final-status list yield nothing.
pub async fn stale_scan_returns_only_pending_and_running_once_longest_silent_first(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let waiting = h.execution(&ctx, Some("n1")).await;
    let working = h.running_execution(&ctx, Some("n1")).await;
    let done = h.running_execution(&ctx, Some("n1")).await;
    s.update_execution_status(&ctx, &done, completed())
        .await
        .unwrap();
    let failed = h.running_execution(&ctx, Some("n1")).await;
    s.update_execution_status(&ctx, &failed, ExecutionStatus::ExecutionStatusFailed)
        .await
        .unwrap();
    let fresh = h.execution(&ctx, Some("n1")).await;
    for (id, silent_for) in [
        (&waiting, 2000),
        (&working, 1000),
        (&done, 3000),
        (&failed, 3000),
    ] {
        h.control.backdate_heartbeat(&ctx, id, silent_for).await;
    }

    let every_status = vec![
        pending(),
        running(),
        completed(),
        ExecutionStatus::ExecutionStatusFailed,
        pending(),
        running(),
    ];
    let found = h.stale(&ctx, THRESHOLD, every_status).await;
    let ids: Vec<String> = found.iter().map(|(_, e)| e.execution_id.clone()).collect();
    assert_eq!(
        ids,
        vec![waiting.clone(), working.clone()],
        "longest silent first, final statuses never"
    );
    for (scope, _) in &found {
        assert_eq!(
            (scope.tenant_id(), scope.namespace()),
            (ctx.tenant_id(), ctx.namespace())
        );
    }
    assert!(!ids.contains(&fresh));

    assert!(h.stale(&ctx, THRESHOLD, vec![completed()]).await.is_empty());
    assert!(h.stale(&ctx, THRESHOLD, vec![]).await.is_empty());
    let only_running = h.stale(&ctx, THRESHOLD, vec![running(), running()]).await;
    assert_eq!(only_running.len(), 1);
    assert_eq!(only_running[0].1.execution_id, working);
    // A longer threshold keeps only what has been silent for longer
    let beyond = h.stale(&ctx, 1500, vec![pending(), running()]).await;
    assert_eq!(
        beyond
            .iter()
            .map(|(_, e)| e.execution_id.clone())
            .collect::<Vec<_>>(),
        vec![waiting]
    );
    // Another scope's scan does not see this scope's executions
    let elsewhere = h.scope();
    assert!(h
        .stale(&elsewhere, THRESHOLD, vec![pending(), running()])
        .await
        .is_empty());
}

/// Of two concurrent claims of a stale execution exactly one wins and the other gets
/// `ConcurrentUpdate`; a fresh, finished or already claimed execution cannot be claimed; a
/// missing or foreign one is `NotFound`.
pub async fn exactly_one_of_two_claims_wins(h: Harness) {
    let s = &*h.storage;
    let (ctx, foreign) = (h.scope(), h.scope());
    let id = h.running_execution(&ctx, Some("dead-node")).await;
    h.control.backdate_heartbeat(&ctx, &id, 1000).await;

    let (a, b) = tokio::join!(
        s.claim_stale_execution(&ctx, &id, "node-a", THRESHOLD, first_resume()),
        s.claim_stale_execution(&ctx, &id, "node-b", THRESHOLD, first_resume())
    );
    let outcomes = [("node-a", a), ("node-b", b)];
    let winners: Vec<&str> = outcomes
        .iter()
        .filter(|(_, r)| r.is_ok())
        .map(|(node, _)| *node)
        .collect();
    assert_eq!(winners.len(), 1, "{outcomes:?}");
    let loser = outcomes
        .iter()
        .find_map(|(_, r)| r.as_ref().err())
        .expect("one claim lost");
    assert!(
        matches!(loser, WorkflowError::ConcurrentUpdate(_)),
        "{loser:?}"
    );
    assert_eq!(
        s.get_execution(&ctx, &id).await.unwrap().node_id,
        winners[0]
    );

    // The takeover refreshed the heartbeat: nobody can claim it again
    assert_error!(
        s.claim_stale_execution(&ctx, &id, "node-c", THRESHOLD, first_resume())
            .await,
        WorkflowError::ConcurrentUpdate(_),
        "claiming a freshly claimed execution"
    );
    let fresh = h.execution(&ctx, Some("alive")).await;
    assert_error!(
        s.claim_stale_execution(&ctx, &fresh, "node-c", THRESHOLD, first_resume())
            .await,
        WorkflowError::ConcurrentUpdate(_),
        "claiming a fresh execution"
    );
    let finished = h.running_execution(&ctx, Some("dead-node")).await;
    s.update_execution_status(&ctx, &finished, completed())
        .await
        .unwrap();
    h.control.backdate_heartbeat(&ctx, &finished, 1000).await;
    assert_error!(
        s.claim_stale_execution(&ctx, &finished, "node-c", THRESHOLD, first_resume())
            .await,
        WorkflowError::ConcurrentUpdate(_),
        "claiming a finished execution"
    );
    assert_error!(
        s.claim_stale_execution(&ctx, "missing", "node-c", THRESHOLD, first_resume())
            .await,
        WorkflowError::NotFound(_),
        "claiming a missing execution"
    );
    assert_error!(
        s.claim_stale_execution(&foreign, &id, "node-c", THRESHOLD, first_resume())
            .await,
        WorkflowError::NotFound(_),
        "claiming a foreign execution"
    );
}

/// An execution without a heartbeat is as stale as its last update says, in a claim.
///
/// DynamoDB's recovery index is keyed by the heartbeat, so its scan cannot nominate such an
/// item (see the `ddb` module documentation); the claim, which reads the item, treats it like
/// the SQL backend does.
pub async fn an_execution_without_a_heartbeat_is_as_stale_as_its_last_update(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let old = h.running_execution(&ctx, Some("dead-node")).await;
    let recent = h.running_execution(&ctx, Some("dead-node")).await;
    h.control.backdate_without_heartbeat(&ctx, &old, 1000).await;
    h.control.backdate_without_heartbeat(&ctx, &recent, 0).await;

    assert_error!(
        s.claim_stale_execution(&ctx, &recent, "node-a", THRESHOLD, first_resume())
            .await,
        WorkflowError::ConcurrentUpdate(_),
        "claiming a recently updated execution without a heartbeat"
    );
    s.claim_stale_execution(&ctx, &old, "node-a", THRESHOLD, first_resume())
        .await
        .unwrap();
    assert_eq!(s.get_execution(&ctx, &old).await.unwrap().node_id, "node-a");
}

/// Releasing a node's ownership frees its RUNNING executions of the caller's scope at once:
/// no owner, stale for any threshold, claimable, and the old owner's heartbeat is refused;
/// other nodes', other statuses' and other scopes' executions are untouched.
pub async fn release_ownership_frees_running_executions_of_the_node(h: Harness) {
    let s = &*h.storage;
    let (ctx, foreign) = (h.scope(), h.scope());
    let mine = h.running_execution(&ctx, Some("node-1")).await;
    let other_node = h.running_execution(&ctx, Some("node-2")).await;
    let waiting = h.execution(&ctx, Some("node-1")).await;
    let foreign_mine = h.running_execution(&foreign, Some("node-1")).await;
    assert!(h
        .stale(&ctx, THRESHOLD, vec![pending(), running()])
        .await
        .is_empty());

    assert_eq!(s.release_ownership(&ctx, "node-1").await.unwrap(), 1);

    let stale = h.stale(&ctx, THRESHOLD, vec![pending(), running()]).await;
    assert_eq!(
        stale.len(),
        1,
        "only the released execution is stale at once"
    );
    assert_eq!(stale[0].1.execution_id, mine);
    let released = s.get_execution(&ctx, &mine).await.unwrap();
    assert_eq!(
        (released.node_id.as_str(), released.execution_status()),
        ("", running())
    );
    for (scope, id, node) in [
        (&ctx, &other_node, "node-2"),
        (&ctx, &waiting, "node-1"),
        (&foreign, &foreign_mine, "node-1"),
    ] {
        assert_eq!(s.get_execution(scope, id).await.unwrap().node_id, node);
    }

    assert_error!(
        s.update_heartbeat(&ctx, &mine, "node-1").await,
        WorkflowError::ConcurrentUpdate(_),
        "a heartbeat from the former owner"
    );
    s.claim_stale_execution(&ctx, &mine, "node-3", THRESHOLD, first_resume())
        .await
        .unwrap();
    assert_eq!(
        s.get_execution(&ctx, &mine).await.unwrap().node_id,
        "node-3"
    );
    assert_eq!(
        s.release_ownership(&ctx, "node-1").await.unwrap(),
        0,
        "releasing again finds nothing"
    );
    assert_eq!(
        s.release_ownership(&foreign, "node-1").await.unwrap(),
        1,
        "each scope releases its own"
    );
}

// ============================================================================
// Write fencing, definition validation, history strictness
// ============================================================================

/// A step execution is completed only while it is RUNNING: a second completion, or a late one
/// after the row was closed as CANCELLED, is `ConcurrentUpdate` and the row keeps its first
/// outcome.
pub async fn a_closed_step_execution_is_not_written_again(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let id = h.execution(&ctx, None).await;
    let done = s
        .create_step_execution(&ctx, &id, "s", json!({}))
        .await
        .unwrap();
    let interrupted = s
        .create_step_execution_with_attempt(&ctx, &id, "s", json!({}), 2)
        .await
        .unwrap();

    s.complete_step_execution(
        &ctx,
        &done,
        StepStatus::StepStatusCompleted,
        Some(json!({"first": "yes"})),
        None,
    )
    .await
    .unwrap();
    let again = s
        .complete_step_execution(
            &ctx,
            &done,
            StepStatus::StepStatusFailed,
            None,
            Some("late".to_string()),
        )
        .await;
    assert_error!(
        again,
        WorkflowError::ConcurrentUpdate(_),
        "completing a completed step"
    );
    let kept = s.get_step_execution(&ctx, &done).await.unwrap();
    assert_eq!(kept.step_status(), StepStatus::StepStatusCompleted);
    assert_eq!(kept.output_value(), Some(json!({"first": "yes"})));
    assert!(kept.error.is_empty());

    // A resume closed the crashed attempt; the zombie reports it completed
    let close = s
        .complete_step_execution(
            &ctx,
            &interrupted,
            StepStatus::StepStatusCancelled,
            None,
            Some("interrupted".to_string()),
        )
        .await;
    close.unwrap();
    let zombie = s
        .complete_step_execution(
            &ctx,
            &interrupted,
            StepStatus::StepStatusCompleted,
            Some(json!({"zombie": "yes"})),
            None,
        )
        .await;
    assert_error!(
        zombie,
        WorkflowError::ConcurrentUpdate(_),
        "a zombie's late completion"
    );
    let cancelled = s.get_step_execution(&ctx, &interrupted).await.unwrap();
    assert_eq!(cancelled.step_status(), StepStatus::StepStatusCancelled);
    assert_eq!(cancelled.error, "interrupted");
    assert!(cancelled.output_value().is_none());

    // A missing step is still NotFound, not a lost race
    let missing = s
        .complete_step_execution(&ctx, "missing", StepStatus::StepStatusCompleted, None, None)
        .await;
    assert_error!(
        missing,
        WorkflowError::NotFound(_),
        "completing a missing step"
    );
}

/// An execution in a final status (COMPLETED, FAILED, CANCELLED, TIMED_OUT) is not written
/// again: its status and its output stay as they are, with or without an expected version, and
/// the refusal is `ConcurrentUpdate`.
pub async fn a_final_execution_is_not_written_again(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let finals = [
        ExecutionStatus::ExecutionStatusCompleted,
        ExecutionStatus::ExecutionStatusFailed,
        ExecutionStatus::ExecutionStatusCancelled,
        ExecutionStatus::ExecutionStatusTimedOut,
    ];
    for final_status in finals {
        let id = h.running_execution(&ctx, None).await;
        s.update_execution_output(&ctx, &id, json!({"result": "first"}))
            .await
            .unwrap();
        s.update_execution_status(&ctx, &id, final_status.clone())
            .await
            .unwrap();
        let at = format!("{final_status:?}");

        let status = s.update_execution_status(&ctx, &id, completed()).await;
        assert_error!(
            status,
            WorkflowError::ConcurrentUpdate(_),
            format!("status of a {at} execution")
        );
        let revived = s.update_execution_status(&ctx, &id, running()).await;
        assert_error!(
            revived,
            WorkflowError::ConcurrentUpdate(_),
            format!("reviving a {at} execution")
        );
        let output = s
            .update_execution_output(&ctx, &id, json!({"result": "second"}))
            .await;
        assert_error!(
            output,
            WorkflowError::ConcurrentUpdate(_),
            format!("output of a {at} execution")
        );
        // Created (1), RUNNING (2), output (3), final status (4): the version is current
        let versioned = s
            .update_execution_status_with_version(&ctx, &id, completed(), Some(4))
            .await;
        assert_error!(
            versioned,
            WorkflowError::ConcurrentUpdate(_),
            format!("versioned status of a {at} execution")
        );

        let kept = s.get_execution(&ctx, &id).await.unwrap();
        assert_eq!(kept.execution_status(), final_status, "{at}");
        assert_eq!(
            kept.output_value(),
            Some(json!({"result": "first"})),
            "{at}"
        );
    }
}

/// A definition in which two steps would be recorded under one id is `InvalidDefinition` and
/// stores nothing: duplicate step ids, duplicate branch ids, a branch named like a step, and
/// a step or branch named like an item of a map step (`{step}-item-{i}`). A near miss is fine.
pub async fn definitions_with_repeated_step_ids_are_refused(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let task =
        |id: &str| make_step(id, id, StepType::StepTypeTask, json!({}), None, None, None).unwrap();
    let branches = |ids: &[&str]| {
        let branches: Vec<_> = ids.iter().map(|id| json!({"id": id})).collect();
        make_step(
            "p",
            "p",
            StepType::StepTypeParallel,
            json!({"branches": branches}),
            None,
            None,
            None,
        )
        .unwrap()
    };
    let map = || {
        let config = json!({"items": [1, 2], "iterator": {"action": "succeed"}});
        make_step("m", "m", StepType::StepTypeMap, config, None, None, None).unwrap()
    };
    let invalid = [
        ("duplicate step ids", vec![task("a"), task("a")]),
        ("duplicate branch ids", vec![branches(&["x", "x"])]),
        (
            "a branch named like a step",
            vec![task("x"), branches(&["x"])],
        ),
        (
            "a step named like a map item",
            vec![map(), task("m-item-1")],
        ),
        (
            "a branch named like a map item",
            vec![map(), branches(&["m-item-0"])],
        ),
    ];
    for (what, steps) in invalid {
        let definition = make_workflow_definition("wf", "Workflow", "1.0", steps);
        let saved = s.save_definition(&ctx, &definition).await;
        assert_error!(
            saved,
            WorkflowError::InvalidDefinition(_),
            format!("save_definition with {what}")
        );
    }
    assert!(
        all_definitions(s, &ctx, None).await.unwrap().is_empty(),
        "a refused definition was stored"
    );

    let fine = make_workflow_definition(
        "wf",
        "Workflow",
        "1.0",
        vec![map(), task("m-item-2"), branches(&["x", "y"])],
    );
    s.save_definition(&ctx, &fine).await.unwrap();
}

/// A step row that cannot be read fails the history read with a `Storage` error that names the
/// row, instead of being skipped: a resume replays this history. The other rows stay readable
/// one by one.
pub async fn an_unreadable_history_row_fails_the_read_naming_it(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let id = h.execution(&ctx, None).await;
    let good = s
        .create_step_execution(&ctx, &id, "good", json!({}))
        .await
        .unwrap();
    let bad = s
        .create_step_execution(&ctx, &id, "bad", json!({}))
        .await
        .unwrap();
    s.complete_step_execution(
        &ctx,
        &good,
        StepStatus::StepStatusCompleted,
        Some(json!({"ok": "yes"})),
        None,
    )
    .await
    .unwrap();
    s.complete_step_execution(
        &ctx,
        &bad,
        StepStatus::StepStatusCompleted,
        Some(json!({"ok": "yes"})),
        None,
    )
    .await
    .unwrap();
    assert_eq!(full_history(s, &ctx, &id).await.unwrap().len(), 2);

    h.control.corrupt_step_output(&ctx, &id, &bad).await;

    let history = full_history(s, &ctx, &id).await;
    match history.err() {
        Some(WorkflowError::Storage(message)) => {
            assert!(message.contains(&bad), "the error names the row: {message}");
            assert!(
                !message.contains("oops"),
                "the error must not echo the payload: {message}"
            );
        }
        other => panic!("expected a Storage error naming the row, got {other:?}"),
    }
    assert_eq!(
        s.get_step_execution(&ctx, &good)
            .await
            .unwrap()
            .output_value(),
        Some(json!({"ok": "yes"}))
    );
}

/// More executions than one label lookup batch holds (the SQL backend reads labels 500 at a
/// time) all come back, each with its own labels.
pub async fn labels_are_returned_across_the_lookup_batch_boundary(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    h.define(&ctx, "wf", "1.0", "Workflow").await;
    let mut expected = HashMap::new();
    for index in 0..501 {
        let labels: HashMap<String, String> =
            [("n".to_string(), index.to_string())].into_iter().collect();
        let id = s
            .create_execution(&ctx, "wf", "1.0", json!({}), labels.clone())
            .await
            .unwrap();
        expected.insert(id, labels);
    }

    // One page of 600 holds all 501: the labels of one page are read in two batches (500 + 1)
    let page = s
        .list_executions_by_status(
            &ctx,
            vec![pending()],
            None,
            None,
            CursorPageRequest::first(600),
        )
        .await
        .unwrap();
    assert_eq!(page.next, None, "a page that holds everything has no next");
    let listed = page.items;

    assert_eq!(listed.len(), 501);
    for execution in listed {
        assert_eq!(
            Some(&execution.labels),
            expected.get(&execution.execution_id),
            "{}",
            execution.execution_id
        );
    }
}

// ============================================================================
// Paging
// ============================================================================

/// Asserts the shape of a paged read of `count` rows with `limit` per page: every page but the
/// last is full and has a next token, the last holds the rest and has none, so a result of
/// exactly `k * limit` rows has no next token on its last page and an empty list is one empty
/// page.
fn assert_shape<T>(
    pages: &[plexspaces_common::paging::Page<T>],
    count: usize,
    limit: usize,
    what: &str,
) {
    let expected_pages = count.div_ceil(limit).max(1);
    assert_eq!(
        pages.len(),
        expected_pages,
        "{what}: pages for {count} rows of {limit}"
    );
    for (index, page) in pages.iter().enumerate() {
        let last = index + 1 == pages.len();
        let expected_len = if last { count - index * limit } else { limit };
        assert_eq!(
            page.items.len(),
            expected_len,
            "{what}: page {index} of {count} rows"
        );
        assert_eq!(
            page.next.is_none(),
            last,
            "{what}: next token of page {index} of {count} rows"
        );
    }
}

/// Asserts that `result` failed with `InvalidDefinition` (the kind of every bad limit and token)
/// and that the message contains `expected`.
fn assert_invalid<T: std::fmt::Debug>(
    result: Result<T, WorkflowError>,
    expected: &str,
    what: &str,
) {
    match result {
        Err(WorkflowError::InvalidDefinition(message)) => {
            assert!(message.contains(expected), "{what}: {message}")
        }
        other => panic!("{what}: expected InvalidDefinition({expected:?}), got {other:?}"),
    }
}

/// Every list pages exactly: at `k * limit` rows and at `k * limit + 1` rows the pages are full
/// but the last, a result of exactly `limit` rows has no next token, and the pages concatenate to
/// the rows in order (executions in creation order, versions in byte order, steps oldest first).
pub async fn every_list_pages_exactly_at_the_boundaries(h: Harness) {
    let s = &*h.storage;
    const LIMIT: usize = 4;
    for count in [LIMIT, 2 * LIMIT, 2 * LIMIT + 1, 3 * LIMIT, 3 * LIMIT + 1] {
        let ctx = h.scope();
        let mut executions = Vec::new();
        for _ in 0..count {
            executions.push(h.execution(&ctx, None).await);
        }
        let read = pages(LIMIT, |page| {
            s.list_executions_by_status(&ctx, vec![pending()], None, None, page)
        })
        .await;
        assert_shape(&read, count, LIMIT, "executions");
        let listed: Vec<WorkflowExecution> = read.into_iter().flat_map(|page| page.items).collect();
        assert_eq!(ids_of(&listed), executions, "executions of {count}");

        let versions: Vec<String> = (0..count).map(|index| format!("v{index:03}")).collect();
        for version in &versions {
            h.define(&ctx, "wide", version, "Wide").await;
        }
        let read = pages(LIMIT, |page| s.list_definition_versions(&ctx, "wide", page)).await;
        assert_shape(&read, count, LIMIT, "versions");
        let listed: Vec<String> = read.into_iter().flat_map(|page| page.items).collect();
        assert_eq!(listed, versions, "versions of {count}");

        let read = pages(LIMIT, |page| s.list_definitions(&ctx, Some("Wide"), page)).await;
        assert_shape(&read, count, LIMIT, "definitions");
        let listed: Vec<String> = read
            .into_iter()
            .flat_map(|page| page.items)
            .map(|d| d.version)
            .collect();
        assert_eq!(listed, versions, "definitions of {count}");

        let owner = executions[0].clone();
        let mut steps = Vec::new();
        for index in 0..count {
            steps.push(
                s.create_step_execution(&ctx, &owner, &format!("s{index}"), json!({}))
                    .await
                    .unwrap(),
            );
        }
        let read = pages(LIMIT, |page| {
            s.get_step_execution_history(&ctx, &owner, page)
        })
        .await;
        assert_shape(&read, count, LIMIT, "steps");
        let listed: Vec<String> = read
            .into_iter()
            .flat_map(|page| page.items)
            .map(|step| step.step_execution_id)
            .collect();
        assert_eq!(listed, steps, "steps of {count}");
    }
}

/// A list with nothing in it, and a status list with no statuses, are one empty page without a
/// next token, from every list.
pub async fn empty_lists_are_one_empty_page_without_a_next_token(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let first = || CursorPageRequest::first(5);
    let scope = Some((ctx.tenant_id(), ctx.namespace()));

    let page = s.list_definitions(&ctx, None, first()).await.unwrap();
    assert_eq!((page.items.len(), page.next), (0, None), "definitions");
    let page = s
        .list_definition_versions(&ctx, "wf", first())
        .await
        .unwrap();
    assert_eq!((page.items.len(), page.next), (0, None), "versions");
    let page = s
        .list_executions_by_status(&ctx, vec![pending(), running()], None, None, first())
        .await
        .unwrap();
    assert_eq!((page.items.len(), page.next), (0, None), "executions");
    let page = s
        .list_executions_by_status(&ctx, vec![], None, None, first())
        .await
        .unwrap();
    assert_eq!(
        (page.items.len(), page.next),
        (0, None),
        "executions of no status"
    );
    let page = s
        .list_stale_executions(&recovery(), scope, THRESHOLD, vec![running()], first())
        .await
        .unwrap();
    assert_eq!((page.items.len(), page.next), (0, None), "stale");
    let page = s
        .list_stale_executions(&recovery(), scope, THRESHOLD, vec![], first())
        .await
        .unwrap();
    assert_eq!(
        (page.items.len(), page.next),
        (0, None),
        "stale of no status"
    );

    let id = h.execution(&ctx, None).await;
    let page = s
        .get_step_execution_history(&ctx, &id, first())
        .await
        .unwrap();
    assert_eq!(
        (page.items.len(), page.next),
        (0, None),
        "history without steps"
    );
}

/// A limit of 0 or above the maximum is `InvalidDefinition` from every list (the storage
/// rejects, it does not clamp); the maximum itself and a malformed token are handled as well.
pub async fn limits_outside_the_allowed_range_and_bad_tokens_are_rejected(h: Harness) {
    use plexspaces_common::paging::MAX_PAGE_SIZE;
    let s = &*h.storage;
    let ctx = h.scope();
    let id = h.execution(&ctx, None).await;
    let scope = Some((ctx.tenant_id(), ctx.namespace()));
    let token_less = |limit: usize| CursorPageRequest::first(limit);

    for limit in [0, MAX_PAGE_SIZE + 1, usize::MAX] {
        let at = format!("limit {limit}");
        assert_invalid(
            s.list_definitions(&ctx, None, token_less(limit)).await,
            "limit",
            &at,
        );
        assert_invalid(
            s.list_definition_versions(&ctx, "wf", token_less(limit))
                .await,
            "limit",
            &at,
        );
        assert_invalid(
            s.get_step_execution_history(&ctx, &id, token_less(limit))
                .await,
            "limit",
            &at,
        );
        assert_invalid(
            s.list_executions_by_status(&ctx, vec![pending()], None, None, token_less(limit))
                .await,
            "limit",
            &at,
        );
        assert_invalid(
            s.list_executions_by_status(&ctx, vec![], None, None, token_less(limit))
                .await,
            "limit",
            &at,
        );
        let stale = s
            .list_stale_executions(
                &recovery(),
                scope,
                THRESHOLD,
                vec![running()],
                token_less(limit),
            )
            .await;
        assert_invalid(stale, "limit", &at);
    }
    // The maximum is served
    let page = s
        .list_executions_by_status(&ctx, vec![pending()], None, None, token_less(MAX_PAGE_SIZE))
        .await
        .unwrap();
    assert_eq!(page.items.len(), 1);

    for (token, expected) in [
        ("garbage", "unknown version"),
        ("v1.zz", "malformed"),
        ("v1.00", "malformed"),
    ] {
        let bad = || CursorPageRequest::continuing(5, token);
        let at = format!("token {token:?}");
        assert_invalid(s.list_definitions(&ctx, None, bad()).await, expected, &at);
        assert_invalid(
            s.list_definition_versions(&ctx, "wf", bad()).await,
            expected,
            &at,
        );
        assert_invalid(
            s.get_step_execution_history(&ctx, &id, bad()).await,
            expected,
            &at,
        );
        assert_invalid(
            s.list_executions_by_status(&ctx, vec![pending()], None, None, bad())
                .await,
            expected,
            &at,
        );
        let stale = s
            .list_stale_executions(&recovery(), scope, THRESHOLD, vec![running()], bad())
            .await;
        assert_invalid(stale, expected, &at);
    }
    let too_long = format!("v1.{}", "0".repeat(10_000));
    assert_invalid(
        s.list_definitions(&ctx, None, CursorPageRequest::continuing(5, &too_long))
            .await,
        "too long",
        "a token past the bound",
    );
}

/// A page token names the tenant and namespace it was issued for: another tenant, or another
/// namespace of the same tenant, is rejected from every list with `InvalidDefinition`.
pub async fn a_token_of_another_tenant_or_namespace_is_rejected(h: Harness) {
    let s = &*h.storage;
    let (a, b) = (h.scope(), h.scope());
    let a_other_namespace = h.sibling_namespace(&a);
    let id = h.execution(&a, Some("n")).await;
    for index in 0..3 {
        h.define(&a, "wf", &format!("v{index}"), "Flow").await;
        s.create_step_execution(&a, &id, &format!("s{index}"), json!({}))
            .await
            .unwrap();
        h.execution(&a, Some("n")).await;
    }
    h.control.backdate_heartbeat(&a, &id, 1000).await;
    let second_stale = h.execution(&a, Some("n")).await;
    h.control.backdate_heartbeat(&a, &second_stale, 900).await;

    let in_a = Some((a.tenant_id(), a.namespace()));
    let token = |next: Option<String>| next.expect("a second page exists");
    let definitions = token(
        s.list_definitions(&a, None, CursorPageRequest::first(1))
            .await
            .unwrap()
            .next,
    );
    let versions = token(
        s.list_definition_versions(&a, "wf", CursorPageRequest::first(1))
            .await
            .unwrap()
            .next,
    );
    let steps = token(
        s.get_step_execution_history(&a, &id, CursorPageRequest::first(1))
            .await
            .unwrap()
            .next,
    );
    let executions = token(
        s.list_executions_by_status(&a, vec![pending()], None, None, CursorPageRequest::first(1))
            .await
            .unwrap()
            .next,
    );
    let stale = token(
        s.list_stale_executions(
            &recovery(),
            in_a,
            THRESHOLD,
            vec![pending()],
            CursorPageRequest::first(1),
        )
        .await
        .unwrap()
        .next,
    );

    for (intruder, expected) in [
        (&b, "another tenant"),
        (&a_other_namespace, "another namespace"),
    ] {
        let at = |list: &str| format!("{list} token used by {expected}");
        let with = |token: &String| CursorPageRequest::continuing(1, token);
        assert_invalid(
            s.list_definitions(intruder, None, with(&definitions)).await,
            expected,
            &at("definitions"),
        );
        assert_invalid(
            s.list_definition_versions(intruder, "wf", with(&versions))
                .await,
            expected,
            &at("versions"),
        );
        assert_invalid(
            s.get_step_execution_history(intruder, &id, with(&steps))
                .await,
            expected,
            &at("steps"),
        );
        assert_invalid(
            s.list_executions_by_status(intruder, vec![pending()], None, None, with(&executions))
                .await,
            expected,
            &at("executions"),
        );
        let other_scope = Some((intruder.tenant_id(), intruder.namespace()));
        let scan = s
            .list_stale_executions(
                &recovery(),
                other_scope,
                THRESHOLD,
                vec![pending()],
                with(&stale),
            )
            .await;
        assert_invalid(scan, expected, &at("stale scan of another scope"));
    }
    // The owner can use its own tokens, and a cross-tenant scan accepts a token of any tenant
    assert!(s
        .list_executions_by_status(
            &a,
            vec![pending()],
            None,
            None,
            CursorPageRequest::continuing(1, &executions)
        )
        .await
        .is_ok());
    let unscoped = s
        .list_stale_executions(
            &recovery(),
            None,
            THRESHOLD,
            vec![pending()],
            CursorPageRequest::continuing(1, &stale),
        )
        .await;
    assert!(unscoped.is_ok(), "{unscoped:?}");
}

/// The fields of a token key, unescaped (the inverse of [`token_of`]).
fn token_fields(token: &str) -> Vec<String> {
    let key = plexspaces_common::paging::decode_token(token, usize::MAX)
        .unwrap()
        .unwrap();
    String::from_utf8(key)
        .unwrap()
        .split('\0')
        .map(|field| field.replace("%00", "\0").replace("%25", "%"))
        .collect()
}

/// A token whose key holds `fields`, written as the storages write them (`%` and NUL escaped).
fn token_of(fields: &[String]) -> String {
    let escaped: Vec<String> = fields
        .iter()
        .map(|field| field.replace('%', "%25").replace('\0', "%00"))
        .collect();
    plexspaces_common::paging::encode_token(escaped.join("\0").as_bytes())
}

/// Characters a naive query or key builder would trip on, as the tail of a forged field. Every
/// tail is a legal id (no byte below `#`: a space, `"` or a control character in an id field is
/// a malformed token, see [`a_control_character_or_a_bad_id_byte_in_a_token_is_malformed`]).
const HOSTILE_TAILS: [&str; 4] = ["", "%", "';DROP-TABLE-x;--", "$%25%00"];

/// A forged token of the caller's own scope only moves the sweep: for EVERY list the call
/// succeeds, the page is NOT empty (the forged position is before every row, so the rows
/// remain), and it holds the caller's rows only. Ids and versions carrying `%` or a quote
/// are ordinary positions. A token naming another tenant (also one crafted to look like SQL), or
/// another namespace, is rejected from every list with `InvalidDefinition` and never reaches a
/// query.
pub async fn a_forged_token_of_the_same_scope_only_moves_the_sweep(h: Harness) {
    let s = &*h.storage;
    let (ctx, other) = (h.scope(), h.scope());
    let (tenant, namespace) = (ctx.tenant_id().to_string(), ctx.namespace().to_string());
    let mut mine = Vec::new();
    for _ in 0..5 {
        mine.push(h.running_execution(&ctx, Some("n")).await);
        h.running_execution(&other, Some("n")).await;
    }
    for index in 0..5 {
        h.define(&ctx, &format!("d{index}"), "1", "Flow").await;
        h.define(&other, &format!("d{index}"), "1", "Flow").await;
        h.define(&ctx, "wf", &format!("v{index}"), "Flow").await;
        s.create_step_execution(&ctx, &mine[0], &format!("s{index}"), json!({}))
            .await
            .unwrap();
    }
    for (index, id) in mine.iter().enumerate() {
        h.control
            .backdate_heartbeat(&ctx, id, 1000 + index as i64)
            .await;
    }
    let scope = Some((tenant.as_str(), namespace.as_str()));
    let proof = recovery();
    let first = CursorPageRequest::first(2);
    let next = |token: Option<String>| token.expect("a second page exists");
    let tokens = ForgedTokens {
        executions: next(
            s.list_executions_by_status(&ctx, vec![running()], None, None, first.clone())
                .await
                .unwrap()
                .next,
        ),
        definitions: next(
            s.list_definitions(&ctx, None, first.clone())
                .await
                .unwrap()
                .next,
        ),
        versions: next(
            s.list_definition_versions(&ctx, "wf", first.clone())
                .await
                .unwrap()
                .next,
        ),
        steps: next(
            s.get_step_execution_history(&ctx, &mine[0], first.clone())
                .await
                .unwrap()
                .next,
        ),
        stale: next(
            s.list_stale_executions(&proof, scope, THRESHOLD, vec![running()], first)
                .await
                .unwrap()
                .next,
        ),
    };
    let before = h.control.position_before_every_row();
    assert_forged_positions_keep_the_rows(s, &ctx, &mine, (&tokens, before.as_str())).await;
    assert_foreign_scopes_are_rejected(s, (&ctx, &other), &mine[0], &tokens).await;
}

/// Position fields forged to before every row, id and version fields hostile (`%`, quotes, NUL):
/// every list still succeeds and sweeps ALL of the caller's rows, and only those. `mine` are the
/// caller's five RUNNING executions, `tokens` the tokens the storage issued for its lists and
/// `before` the backend's time position that sorts before every row
/// ([`StorageControl::position_before_every_row`]).
async fn assert_forged_positions_keep_the_rows(
    s: &dyn WorkflowStorage,
    ctx: &RequestContext,
    mine: &[String],
    (tokens, before): (&ForgedTokens, &str),
) {
    let ForgedTokens {
        executions,
        definitions,
        versions,
        steps,
        stale,
    } = tokens;
    for tail in HOSTILE_TAILS {
        let at = format!("tail {tail:?}");
        let mut fields = token_fields(executions);
        (fields[2], fields[3]) = (before.to_string(), format!("forged{tail}"));
        let swept = collect_after(
            CursorPageRequest::continuing(2, &token_of(&fields)),
            |page| s.list_executions_by_status(ctx, vec![running()], None, None, page),
        )
        .await
        .unwrap();
        assert_eq!(ids_of(&swept), mine, "executions, {at}");

        let mut fields = token_fields(definitions);
        (fields[2], fields[3]) = (format!("0{tail}"), "0".to_string());
        let swept = collect_after(
            CursorPageRequest::continuing(2, &token_of(&fields)),
            |page| s.list_definitions(ctx, None, page),
        )
        .await
        .unwrap();
        assert_eq!(
            swept.len(),
            5 + 6,
            "definitions (d0..d4 and the six versions of wf), {at}"
        );

        let mut fields = token_fields(versions);
        fields[3] = format!("0{tail}");
        let swept = collect_after(
            CursorPageRequest::continuing(2, &token_of(&fields)),
            |page| s.list_definition_versions(ctx, "wf", page),
        )
        .await
        .unwrap();
        assert_eq!(swept.len(), 6, "versions (1.0 and v0..v4), {at}");

        // A step id is `{execution}:{ulid}` on DynamoDB and a bare ULID on SQL: keep whatever
        // precedes the last colon and put a position before every ULID after it
        let mut fields = token_fields(steps);
        let step_id = fields[2].clone();
        let prefix = step_id
            .rsplit_once(':')
            .map_or(String::new(), |(execution, _)| format!("{execution}:"));
        fields[2] = format!("{prefix}0{tail}");
        let swept = collect_after(
            CursorPageRequest::continuing(2, &token_of(&fields)),
            |page| s.get_step_execution_history(ctx, &mine[0], page),
        )
        .await
        .unwrap();
        assert_eq!(swept.len(), 5, "steps, {at}");
    }

    assert_forged_stale_position_keeps_the_rows(s, ctx, mine, stale).await;
}

/// The stale scan: the position (last seen) forged to before every row, the ids kept (DynamoDB
/// checks that an id hashes to the shard of its cursor): all of the caller's rows remain.
async fn assert_forged_stale_position_keeps_the_rows(
    s: &dyn WorkflowStorage,
    ctx: &RequestContext,
    mine: &[String],
    stale: &str,
) {
    let (tenant, namespace) = (ctx.tenant_id().to_string(), ctx.namespace().to_string());
    let scope = Some((tenant.as_str(), namespace.as_str()));
    let proof = recovery();
    let mut fields = token_fields(stale);
    // The last-seen field is an epoch integer on every backend
    if fields.len() == 4 {
        fields[2] = "0".to_string();
    } else {
        for cursor in fields.chunks_mut(5).filter(|cursor| !cursor[1].is_empty()) {
            cursor[1] = "0".to_string();
        }
    }
    let swept = collect_after(
        CursorPageRequest::continuing(2, &token_of(&fields)),
        |page| s.list_stale_executions(&proof, scope, THRESHOLD, vec![running()], page),
    )
    .await
    .unwrap();
    assert_eq!(swept.len(), 5, "stale");
    assert!(swept
        .iter()
        .all(|(scope, e)| scope.tenant_id() == tenant && mine.contains(&e.execution_id)));
}

/// The first-page-following tokens of every list, as the storage issued them.
struct ForgedTokens {
    executions: String,
    definitions: String,
    versions: String,
    steps: String,
    stale: String,
}

/// Another tenant, tenants crafted to look like SQL or to hold `%`, and another
/// namespace, written into the tokens of every list: each is rejected with `InvalidDefinition`
/// naming the scope, before any query. `ctx` is the caller, `other` a tenant that owns rows.
async fn assert_foreign_scopes_are_rejected(
    s: &dyn WorkflowStorage,
    (ctx, other): (&RequestContext, &RequestContext),
    execution: &str,
    tokens: &ForgedTokens,
) {
    let ForgedTokens {
        executions,
        definitions,
        versions,
        steps,
        stale,
    } = tokens;
    let (tenant, namespace) = (ctx.tenant_id().to_string(), ctx.namespace().to_string());
    let scope = Some((tenant.as_str(), namespace.as_str()));
    let proof = recovery();
    let victim = other.tenant_id().to_string();
    for (field_tenant, field_namespace, expected) in [
        (victim.as_str(), namespace.as_str(), "another tenant"),
        ("a' OR '1'='1", namespace.as_str(), "another tenant"),
        ("%", namespace.as_str(), "another tenant"),
        (tenant.as_str(), "ns%", "another namespace"),
        (tenant.as_str(), "ns'\"", "another namespace"),
    ] {
        let at = |list: &str| format!("{list} with scope {field_tenant:?}/{field_namespace:?}");
        let scoped = |token: &str| {
            let mut fields = token_fields(token);
            (fields[0], fields[1]) = (field_tenant.to_string(), field_namespace.to_string());
            CursorPageRequest::continuing(2, &token_of(&fields))
        };
        assert_invalid(
            s.list_executions_by_status(ctx, vec![running()], None, None, scoped(executions))
                .await,
            expected,
            &at("executions"),
        );
        assert_invalid(
            s.list_definitions(ctx, None, scoped(definitions)).await,
            expected,
            &at("definitions"),
        );
        assert_invalid(
            s.list_definition_versions(ctx, "wf", scoped(versions))
                .await,
            expected,
            &at("versions"),
        );
        assert_invalid(
            s.get_step_execution_history(ctx, execution, scoped(steps))
                .await,
            expected,
            &at("steps"),
        );
        let mut fields = token_fields(stale);
        if fields.len() == 4 {
            (fields[0], fields[1]) = (field_tenant.to_string(), field_namespace.to_string());
        } else {
            for cursor in fields.chunks_mut(5).filter(|cursor| !cursor[1].is_empty()) {
                (cursor[2], cursor[3]) = (field_tenant.to_string(), field_namespace.to_string());
            }
        }
        let page = CursorPageRequest::continuing(2, &token_of(&fields));
        let scan = s
            .list_stale_executions(&proof, scope, THRESHOLD, vec![running()], page)
            .await;
        assert_invalid(scan, expected, &at("stale"));
    }
}

/// A token whose key parts do not fit the list it is used with is `InvalidDefinition`, never an
/// internal error: a version token for another definition, a number where a position must be
/// one, a field count of another list.
pub async fn tokens_that_do_not_fit_the_query_are_invalid_arguments(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let id = h.execution(&ctx, None).await;
    h.define(&ctx, "other", "1", "Flow").await;
    let (tenant, namespace) = (ctx.tenant_id().to_string(), ctx.namespace().to_string());
    let with = |fields: &[&str]| {
        let mut all = vec![tenant.clone(), namespace.clone()];
        all.extend(fields.iter().map(|field| field.to_string()));
        CursorPageRequest::continuing(2, &token_of(&all))
    };
    // The versions of "wf" cannot continue after a token of "other"
    assert_invalid(
        s.list_definition_versions(&ctx, "wf", with(&["other", "1"]))
            .await,
        "malformed",
        "versions of another definition",
    );
    // An execution token must carry a creation time, and an id
    assert_invalid(
        s.list_executions_by_status(&ctx, vec![pending()], None, None, with(&["x", "id"]))
            .await,
        "malformed",
        "executions, no time",
    );
    // A field count of another list
    assert_invalid(
        s.list_executions_by_status(&ctx, vec![pending()], None, None, with(&["1"]))
            .await,
        "malformed",
        "executions, one field",
    );
    assert_invalid(
        s.list_definitions(&ctx, None, with(&["a"])).await,
        "malformed",
        "definitions, one field",
    );
    assert_invalid(
        s.get_step_execution_history(&ctx, &id, with(&[])).await,
        "malformed",
        "steps, no field",
    );
    let scope = Some((tenant.as_str(), namespace.as_str()));
    let scan = s
        .list_stale_executions(
            &recovery(),
            scope,
            THRESHOLD,
            vec![running()],
            with(&["soon", "id"]),
        )
        .await;
    assert_invalid(scan, "malformed", "stale, no number");
}

/// A control character (NUL included) in ANY field of a token, or a byte below `#` in an id or
/// version field, is a malformed token from every list, before a query: PostgreSQL rejects a NUL
/// in a text parameter, which would otherwise be an `INTERNAL` error for a forged token.
pub async fn a_control_character_or_a_bad_id_byte_in_a_token_is_malformed(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let id = h.execution(&ctx, None).await;
    let (tenant, namespace) = (ctx.tenant_id().to_string(), ctx.namespace().to_string());
    let before = h.control.position_before_every_row();
    let token = |fields: &[&str]| {
        let mut all = vec![tenant.clone(), namespace.clone()];
        all.extend(fields.iter().map(|field| field.to_string()));
        CursorPageRequest::continuing(2, &token_of(&all))
    };
    let scope = Some((tenant.as_str(), namespace.as_str()));
    let proof = recovery();
    for bad in ["a\0b", "\0", "tab\there", "new\nline", "a b", "a!", "a\"b"] {
        let at = |list: &str| format!("{list}, field {bad:?}");
        // Ids and versions of definitions
        assert_invalid(
            s.list_definitions(&ctx, None, token(&[bad, "1.0"])).await,
            "malformed",
            &at("definitions id"),
        );
        assert_invalid(
            s.list_definitions(&ctx, None, token(&["wf", bad])).await,
            "malformed",
            &at("definitions version"),
        );
        assert_invalid(
            s.list_definition_versions(&ctx, "wf", token(&["wf", bad]))
                .await,
            "malformed",
            &at("versions version"),
        );
        // Execution ids, step ids and the ids of the stale scan
        let listed = s
            .list_executions_by_status(&ctx, vec![pending()], None, None, token(&[&before, bad]))
            .await;
        assert_invalid(listed, "malformed", &at("executions id"));
        assert_invalid(
            s.get_step_execution_history(&ctx, &id, token(&[bad])).await,
            "malformed",
            &at("steps id"),
        );
        let scan = s
            .list_stale_executions(
                &proof,
                scope,
                THRESHOLD,
                vec![pending()],
                token(&["0", bad]),
            )
            .await;
        assert_invalid(scan, "malformed", &at("stale id"));
    }
    // A control character in the tenant or namespace field, however it is spelled
    for bad in ["t\0x", "\0", "t\u{7f}", "t\nx"] {
        let forged = |fields: &[&str]| {
            CursorPageRequest::continuing(
                2,
                &token_of(&fields.iter().map(|f| f.to_string()).collect::<Vec<_>>()),
            )
        };
        let at = |list: &str| format!("{list}, tenant {bad:?}");
        assert_invalid(
            s.list_definitions(&ctx, None, forged(&[bad, &namespace, "wf", "1.0"]))
                .await,
            "malformed",
            &at("definitions"),
        );
        let listed = s
            .list_executions_by_status(
                &ctx,
                vec![pending()],
                None,
                None,
                forged(&[bad, &namespace, &before, &id]),
            )
            .await;
        assert_invalid(listed, "malformed", &at("executions"));
        assert_invalid(
            s.get_step_execution_history(&ctx, &id, forged(&[&tenant, bad, "s"]))
                .await,
            "malformed",
            &at("steps namespace"),
        );
        // The unscoped stale scan decodes the tenant too
        let scan = s
            .list_stale_executions(
                &proof,
                None,
                THRESHOLD,
                vec![pending()],
                forged(&[bad, &namespace, "0", &id]),
            )
            .await;
        assert_invalid(scan, "malformed", &at("stale"));
    }
}

/// Definition ids list in byte order on every backend, also ids whose bytes sort close to the
/// key delimiter (`$`, `%`, `&`, `-`): the DynamoDB sort key `{id}#{version}` and the SQL
/// `(id, version)` agree because an id holds no byte below `#`.
pub async fn definition_ids_list_in_byte_order_by_construction(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let mut ids: Vec<String> = [
        "a", "a$", "a$x", "a%", "a&", "a-", "a0", "ab", "b", "a\u{e9}",
    ]
    .iter()
    .map(|id| id.to_string())
    .collect();
    for id in &ids {
        h.define(&ctx, id, "1", "Flow").await;
        h.define(&ctx, id, "10", "Flow").await;
        h.define(&ctx, id, "2", "Flow").await;
    }
    ids.sort();
    let listed = all_definitions(s, &ctx, None).await.unwrap();
    let keys: Vec<(String, String)> = listed
        .iter()
        .map(|d| (d.id.clone(), d.version.clone()))
        .collect();
    let mut expected: Vec<(String, String)> = ids
        .iter()
        .flat_map(|id| ["1", "10", "2"].map(|version| (id.clone(), version.to_string())))
        .collect();
    expected.sort();
    assert_eq!(keys, expected, "definitions in (id, version) byte order");
}

/// One merged order across statuses: a page that crosses from one status into the next keeps the
/// (creation time, id) order of all of them, on every backend, not status by status.
pub async fn a_multi_status_listing_is_one_merged_order_across_status_boundaries(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let mut created = Vec::new();
    for index in 0..9 {
        let id = h.execution(&ctx, None).await;
        match index % 3 {
            1 => s
                .update_execution_status(&ctx, &id, running())
                .await
                .unwrap(),
            2 => s
                .update_execution_status(&ctx, &id, completed())
                .await
                .unwrap(),
            _ => {}
        }
        created.push(id);
    }
    // The statuses are asked in an order unlike the creation order
    let statuses = vec![completed(), pending(), running()];
    let read = pages(4, |page| {
        s.list_executions_by_status(&ctx, statuses.clone(), None, None, page)
    })
    .await;
    assert_shape(&read, 9, 4, "three statuses");
    let listed: Vec<WorkflowExecution> = read.into_iter().flat_map(|page| page.items).collect();
    assert_eq!(ids_of(&listed), created);
    let two = all_executions(s, &ctx, vec![running(), pending()], None)
        .await
        .unwrap();
    let expected: Vec<String> = created
        .iter()
        .enumerate()
        .filter(|(i, _)| i % 3 != 2)
        .map(|(_, id)| id.clone())
        .collect();
    assert_eq!(ids_of(&two), expected, "two of the three statuses");
}

/// A node-filtered listing pages past three rows in (creation time, id) order, across statuses,
/// with the other nodes' and ownerless executions never in it.
pub async fn a_node_filtered_listing_pages_in_creation_order_beyond_three_rows(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let mut mine = Vec::new();
    for index in 0..8 {
        let id = h.execution(&ctx, Some("n1")).await;
        if index % 2 == 1 {
            s.update_execution_status(&ctx, &id, running())
                .await
                .unwrap();
        }
        mine.push(id);
        h.execution(&ctx, Some("n2")).await;
        h.execution(&ctx, None).await;
    }
    let read = pages(3, |page| {
        s.list_executions_by_status(&ctx, vec![pending(), running()], Some("n1"), None, page)
    })
    .await;
    assert_shape(&read, 8, 3, "node n1");
    let listed: Vec<WorkflowExecution> = read.into_iter().flat_map(|page| page.items).collect();
    assert_eq!(ids_of(&listed), mine);
    assert!(listed.iter().all(|e| e.node_id == "n1"));
    let only_running = all_executions(s, &ctx, vec![running()], Some("n1"))
        .await
        .unwrap();
    assert_eq!(
        ids_of(&only_running),
        [&mine[1], &mine[3], &mine[5], &mine[7]]
            .map(String::clone)
            .to_vec()
    );
}

/// A heartbeat between two pages of a node's listing moves nothing: the sweep neither repeats a
/// row nor skips one. (The DynamoDB node index of earlier builds was sorted by the heartbeat and
/// looped here.)
pub async fn heartbeats_between_pages_do_not_move_rows_in_a_node_or_status_listing(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let mut mine = Vec::new();
    for _ in 0..7 {
        mine.push(h.running_execution(&ctx, Some("n1")).await);
    }
    let by_node = |page| s.list_executions_by_status(&ctx, vec![running()], Some("n1"), None, page);
    let by_status = |page| s.list_executions_by_status(&ctx, vec![running()], None, None, page);
    let first_node = by_node(CursorPageRequest::first(2)).await.unwrap();
    let first_status = by_status(CursorPageRequest::first(2)).await.unwrap();
    for id in &mine {
        s.update_heartbeat(&ctx, id, "n1").await.unwrap();
    }
    let rest_node = collect_after(
        CursorPageRequest::following(2, first_node.next.clone()).unwrap(),
        by_node,
    )
    .await
    .unwrap();
    let rest_status = collect_after(
        CursorPageRequest::following(2, first_status.next.clone()).unwrap(),
        by_status,
    )
    .await
    .unwrap();
    let node_ids: Vec<String> = ids_of(&first_node.items)
        .into_iter()
        .chain(ids_of(&rest_node))
        .collect();
    let status_ids: Vec<String> = ids_of(&first_status.items)
        .into_iter()
        .chain(ids_of(&rest_status))
        .collect();
    assert_eq!(node_ids, mine, "node listing");
    assert_eq!(status_ids, mine, "status listing");
}

/// A status change between two pages neither repeats nor loses a row of a multi-status sweep, and
/// a single-status sweep simply stops listing the row that left the status.
pub async fn a_status_change_between_pages_neither_repeats_nor_loses_a_row(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let mut created = Vec::new();
    for _ in 0..8 {
        created.push(h.execution(&ctx, None).await);
    }
    let both =
        |page| s.list_executions_by_status(&ctx, vec![pending(), running()], None, None, page);
    let pending_only = |page| s.list_executions_by_status(&ctx, vec![pending()], None, None, page);
    let first_both = both(CursorPageRequest::first(3)).await.unwrap();
    let first_pending = pending_only(CursorPageRequest::first(3)).await.unwrap();
    assert_eq!(ids_of(&first_both.items), created[..3], "three oldest");
    // One row already listed and one not yet listed change status
    s.update_execution_status(&ctx, &created[1], running())
        .await
        .unwrap();
    s.update_execution_status(&ctx, &created[5], running())
        .await
        .unwrap();

    let rest = collect_after(
        CursorPageRequest::following(3, first_both.next).unwrap(),
        both,
    )
    .await
    .unwrap();
    assert_eq!(
        ids_of(&rest),
        created[3..],
        "both statuses: no repeat of created[1], created[5] stays"
    );
    let rest = collect_after(
        CursorPageRequest::following(3, first_pending.next).unwrap(),
        pending_only,
    )
    .await
    .unwrap();
    let expected: Vec<String> = [3, 4, 6, 7].iter().map(|i| created[*i].clone()).collect();
    assert_eq!(
        ids_of(&rest),
        expected,
        "pending only: created[5] left the status"
    );
}

/// A stale scan whose rows all share one heartbeat second pages in (tenant, namespace, id) order,
/// the same on every backend, with nothing repeated or lost at a page boundary inside the tie.
pub async fn a_stale_scan_pages_through_rows_with_equal_heartbeats_in_id_order(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let mut created = Vec::new();
    for _ in 0..7 {
        created.push(h.running_execution(&ctx, Some("dead")).await);
    }
    let at = epoch_now() - 1000;
    for id in &created {
        h.control.set_heartbeat(&ctx, id, at).await;
    }
    let scope = Some((ctx.tenant_id(), ctx.namespace()));
    let proof = recovery();
    let read = pages(2, |page| {
        s.list_stale_executions(&proof, scope, THRESHOLD, vec![running()], page)
    })
    .await;
    let listed: Vec<String> = read
        .into_iter()
        .flat_map(|page| page.items)
        .map(|(_, e)| e.execution_id)
        .collect();
    assert_eq!(
        listed, created,
        "ties are told apart by the id, which increases with creation"
    );
}

/// A name-prefix filter that removes most rows still pages exactly: the matches come back once,
/// in order, and only the last page has no next token. (A DynamoDB page may be short while a
/// cursor is present when its filter hit the per-call cap; the sweep still ends at the same rows.)
pub async fn a_name_filter_that_removes_most_rows_still_pages_exactly(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let mut keep = Vec::new();
    for index in 0..40 {
        let name = if index % 10 == 0 { "Keep" } else { "Drop" };
        h.define(&ctx, &format!("d{index:02}"), "1", name).await;
        if name == "Keep" {
            keep.push(format!("d{index:02}"));
        }
    }
    let read = pages(2, |page| s.list_definitions(&ctx, Some("Keep"), page)).await;
    let (last, rest) = read.split_last().unwrap();
    assert!(last.next.is_none());
    assert!(rest.iter().all(|page| page.next.is_some()));
    let listed: Vec<String> = read
        .iter()
        .flat_map(|page| page.items.iter().map(|d| d.id.clone()))
        .collect();
    assert_eq!(listed, keep);
}

/// The definition filter of the execution listing is part of the query: every page but the last
/// is full, the pages concatenate to the matching executions in creation order, and the filter
/// combines with the node and status filters.
pub async fn the_definition_filter_pages_in_full_pages(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    h.define(&ctx, "wf", "1.0", "Workflow").await;
    h.define(&ctx, "other", "1.0", "Other").await;
    let mut wf = Vec::new();
    for index in 0..5 {
        let node = Some("n1").filter(|_| index % 2 == 0);
        wf.push(
            s.create_execution_with_node(&ctx, "wf", "1.0", json!({}), HashMap::new(), node)
                .await
                .unwrap(),
        );
        s.create_execution_with_node(&ctx, "other", "1.0", json!({}), HashMap::new(), node)
            .await
            .unwrap();
    }
    let read = pages(2, |page| {
        s.list_executions_by_status(&ctx, vec![pending()], None, Some("wf"), page)
    })
    .await;
    assert_shape(&read, 5, 2, "definition wf");
    let listed: Vec<WorkflowExecution> = read.into_iter().flat_map(|page| page.items).collect();
    assert_eq!(ids_of(&listed), wf);
    assert!(listed.iter().all(|e| e.definition_id == "wf"));
    let on_node = pages(2, |page| {
        s.list_executions_by_status(&ctx, vec![pending()], Some("n1"), Some("wf"), page)
    })
    .await;
    assert_shape(&on_node, 3, 2, "definition wf on n1");
    let listed: Vec<WorkflowExecution> = on_node.into_iter().flat_map(|page| page.items).collect();
    assert_eq!(
        ids_of(&listed),
        [&wf[0], &wf[2], &wf[4]].map(String::clone).to_vec()
    );
    let none = s
        .list_executions_by_status(
            &ctx,
            vec![pending()],
            None,
            Some("nobody"),
            CursorPageRequest::first(2),
        )
        .await
        .unwrap();
    assert_eq!((none.items.len(), none.next), (0, None));
}

/// The step history is ordered by step execution id on every backend, which is creation order
/// for one storage instance, and the pages concatenate to it.
pub async fn the_step_history_is_ordered_by_step_execution_id(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let id = h.execution(&ctx, None).await;
    let mut steps = Vec::new();
    for index in 0..8 {
        // Several attempts of the same step, as a retry or a resume writes them
        steps.push(
            s.create_step_execution_with_attempt(
                &ctx,
                &id,
                &format!("s{}", index % 3),
                json!({}),
                index / 3 + 1,
            )
            .await
            .unwrap(),
        );
    }
    let history = full_history(s, &ctx, &id).await.unwrap();
    let listed: Vec<String> = history
        .iter()
        .map(|step| step.step_execution_id.clone())
        .collect();
    let mut sorted = listed.clone();
    sorted.sort();
    assert_eq!(listed, sorted, "ordered by step execution id");
    assert_eq!(
        listed, steps,
        "which is creation order within one storage instance"
    );
}

/// Rows inserted while a sweep is in progress neither repeat nor leave a gap: a definition
/// inserted before the cursor is not returned (the sweep is past it), one inserted after it is,
/// and an execution created mid-sweep arrives on a later page; no row appears twice.
pub async fn rows_inserted_before_and_after_the_cursor_neither_repeat_nor_gap(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    for index in 1..=9 {
        h.define(&ctx, &format!("d{index:02}"), "1", "Flow").await;
    }
    let first = s
        .list_definitions(&ctx, None, CursorPageRequest::first(3))
        .await
        .unwrap();
    let ids = |definitions: &[plexspaces_workflow::WorkflowDefinition]| -> Vec<String> {
        definitions.iter().map(|d| d.id.clone()).collect()
    };
    assert_eq!(ids(&first.items), ["d01", "d02", "d03"]);
    h.define(&ctx, "d00", "1", "Flow").await; // sorts before the cursor
    h.define(&ctx, "d99", "1", "Flow").await; // sorts after it
    let rest = collect_after(
        CursorPageRequest::following(3, first.next).unwrap(),
        |page| s.list_definitions(&ctx, None, page),
    )
    .await
    .unwrap();
    let expected: Vec<String> = ["d04", "d05", "d06", "d07", "d08", "d09", "d99"]
        .map(String::from)
        .to_vec();
    assert_eq!(
        ids(&rest),
        expected,
        "no repeat of d01..d03, no d00, no gap"
    );

    let scope = h.scope();
    let mut created = Vec::new();
    for _ in 0..6 {
        created.push(h.execution(&scope, None).await);
    }
    let page = s
        .list_executions_by_status(
            &scope,
            vec![pending()],
            None,
            None,
            CursorPageRequest::first(3),
        )
        .await
        .unwrap();
    created.push(h.execution(&scope, None).await);
    let rest = collect_after(
        CursorPageRequest::following(3, page.next).unwrap(),
        |page| s.list_executions_by_status(&scope, vec![pending()], None, None, page),
    )
    .await
    .unwrap();
    let all: Vec<String> = ids_of(&page.items)
        .into_iter()
        .chain(ids_of(&rest))
        .collect();
    assert_eq!(
        all, created,
        "the execution created mid-sweep arrives once, last"
    );
}

/// A stale execution claimed between two pages of a scan is not returned any more (it is no
/// longer stale) and nothing else is lost or repeated.
pub async fn a_row_claimed_between_pages_is_dropped_and_nothing_else_is_lost(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let mut stale = Vec::new();
    for silent_for in [6000, 5000, 4000, 3000, 2000, 1000] {
        let id = h.running_execution(&ctx, Some("dead")).await;
        h.control.backdate_heartbeat(&ctx, &id, silent_for).await;
        stale.push(id);
    }
    let scope = Some((ctx.tenant_id(), ctx.namespace()));
    let proof = recovery();
    let scan = |page| s.list_stale_executions(&proof, scope, THRESHOLD, vec![running()], page);
    let first = scan(CursorPageRequest::first(2)).await.unwrap();
    let first_ids: Vec<String> = first
        .items
        .iter()
        .map(|(_, e)| e.execution_id.clone())
        .collect();
    assert_eq!(first_ids, stale[..2], "longest silent first");

    s.claim_stale_execution(&ctx, &stale[3], "new-node", THRESHOLD, first_resume())
        .await
        .unwrap();

    let rest = collect_after(CursorPageRequest::following(2, first.next).unwrap(), scan)
        .await
        .unwrap();
    let rest_ids: Vec<String> = rest.iter().map(|(_, e)| e.execution_id.clone()).collect();
    let expected: Vec<String> = [&stale[2], &stale[4], &stale[5]]
        .map(String::clone)
        .to_vec();
    assert_eq!(
        rest_ids, expected,
        "the claimed row is gone, no other row is lost or repeated"
    );
}

/// The stale scan pages across tenants: with several tenants' rows in one sweep every row comes
/// back exactly once, each with a context for its own tenant.
pub async fn the_stale_scan_pages_across_tenants(h: Harness) {
    let s = &*h.storage;
    let tenants = [h.scope(), h.scope(), h.scope()];
    let mut expected = HashSet::new();
    for (index, ctx) in tenants.iter().enumerate() {
        for round in 0..3 {
            let id = h.running_execution(ctx, Some("dead")).await;
            h.control
                .backdate_heartbeat(ctx, &id, 1000 + 100 * (index as i64 * 3 + round))
                .await;
            expected.insert((ctx.tenant_id().to_string(), id));
        }
    }
    let ours: HashSet<&str> = tenants.iter().map(|ctx| ctx.tenant_id()).collect();
    // No `only_scope`: the sweep crosses tenants (on a shared table, other tests' rows too)
    let proof = recovery();
    let swept = collect(2, |page| {
        s.list_stale_executions(&proof, None, THRESHOLD, vec![running()], page)
    })
    .await
    .unwrap();
    let found: Vec<(String, String)> = swept
        .iter()
        .filter(|(scope, _)| ours.contains(scope.tenant_id()))
        .map(|(scope, e)| (scope.tenant_id().to_string(), e.execution_id.clone()))
        .collect();
    assert_eq!(found.len(), 9, "every row once: {found:?}");
    assert_eq!(found.iter().cloned().collect::<HashSet<_>>(), expected);
}

/// Reading page by page gives the same rows in the same order as one big page: executions, the
/// versions and definitions of one id, and a step history.
pub async fn paged_order_equals_the_single_page_order(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let mut ids = Vec::new();
    for _ in 0..30 {
        ids.push(h.execution(&ctx, None).await);
    }
    let big = CursorPageRequest::first(1000);
    let whole = s
        .list_executions_by_status(&ctx, vec![pending()], None, None, big.clone())
        .await
        .unwrap();
    let paged = collect(7, |page| {
        s.list_executions_by_status(&ctx, vec![pending()], None, None, page)
    })
    .await
    .unwrap();
    assert_eq!(ids_of(&paged), ids_of(&whole.items));
    assert_eq!(ids_of(&paged), ids);

    for index in 0..25 {
        s.create_step_execution(&ctx, &ids[0], &format!("s{index}"), json!({}))
            .await
            .unwrap();
    }
    let whole = s
        .get_step_execution_history(&ctx, &ids[0], big.clone())
        .await
        .unwrap();
    let paged = collect(7, |page| s.get_step_execution_history(&ctx, &ids[0], page))
        .await
        .unwrap();
    let key = |steps: &[plexspaces_workflow::StepExecution]| -> Vec<(String, String)> {
        steps
            .iter()
            .map(|s| (s.step_execution_id.clone(), s.step_id.clone()))
            .collect()
    };
    assert_eq!(
        key(&paged),
        key(&whole.items),
        "the history reassembles to the single read"
    );
    assert_eq!(whole.items.len(), 25);

    for index in 0..25 {
        h.define(&ctx, "wide", &format!("v{index:02}"), "Wide")
            .await;
    }
    let whole = s.list_definitions(&ctx, Some("Wide"), big).await.unwrap();
    let paged = collect(7, |page| s.list_definitions(&ctx, Some("Wide"), page))
        .await
        .unwrap();
    let versions = |definitions: &[plexspaces_workflow::WorkflowDefinition]| -> Vec<String> {
        definitions.iter().map(|d| d.version.clone()).collect()
    };
    assert_eq!(versions(&paged), versions(&whole.items));
}

/// Releasing the executions of a node reads and releases them page by page (the DynamoDB
/// backend pages its owner index): more than two pages of them are all released.
pub async fn release_ownership_releases_more_executions_than_one_page_holds(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    for _ in 0..205 {
        h.running_execution(&ctx, Some("node-1")).await;
    }
    h.running_execution(&ctx, Some("node-2")).await;
    assert_eq!(s.release_ownership(&ctx, "node-1").await.unwrap(), 205);
    let still_owned = all_executions(s, &ctx, vec![running()], Some("node-1"))
        .await
        .unwrap();
    assert!(still_owned.is_empty());
    assert_eq!(
        all_executions(s, &ctx, vec![running()], Some("node-2"))
            .await
            .unwrap()
            .len(),
        1
    );
}

/// A node-filtered listing returns the executions the node CURRENTLY OWNS in a non-final status,
/// identically on every backend: when an execution reaches a final
/// status the node index drops it (DynamoDB removes `node_owner` in the same conditional write),
/// and SQL applies the same rule in its query. The unfiltered listing keeps the execution.
pub async fn a_node_filtered_listing_holds_in_flight_executions_only(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let pending_one = h.execution(&ctx, Some("n")).await;
    let running_one = h.running_execution(&ctx, Some("n")).await;
    let done_one = h.running_execution(&ctx, Some("n")).await;
    let failed_one = h.running_execution(&ctx, Some("n")).await;
    s.update_execution_status(&ctx, &done_one, completed())
        .await
        .unwrap();
    s.update_execution_status(&ctx, &failed_one, ExecutionStatus::ExecutionStatusFailed)
        .await
        .unwrap();

    let every_status = vec![
        pending(),
        running(),
        completed(),
        ExecutionStatus::ExecutionStatusFailed,
    ];
    let owned = all_executions(s, &ctx, every_status.clone(), Some("n"))
        .await
        .unwrap();
    assert_eq!(
        ids_of(&owned),
        vec![pending_one.clone(), running_one.clone()],
        "in-flight only"
    );
    assert!(all_executions(s, &ctx, vec![completed()], Some("n"))
        .await
        .unwrap()
        .is_empty());
    // Without the node filter the finished executions are still listed
    let completed_all = all_executions(s, &ctx, vec![completed()], None)
        .await
        .unwrap();
    assert_eq!(ids_of(&completed_all), vec![done_one.clone()]);
    let everything = all_executions(s, &ctx, every_status, None).await.unwrap();
    assert_eq!(everything.len(), 4);
    // A release reads and releases the running executions the node owns, none of the finished
    assert_eq!(s.release_ownership(&ctx, "n").await.unwrap(), 1);
    assert_eq!(
        s.get_execution(&ctx, &done_one)
            .await
            .unwrap()
            .execution_status(),
        completed()
    );
}

/// A node id over the bound is refused at create, claim, release and the node filter, on every
/// backend (the DynamoDB node index key is limited to 2048 bytes); the longest allowed id works.
pub async fn an_over_long_node_id_is_refused_and_the_longest_allowed_works(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let id = h.execution(&ctx, None).await;
    let longest = "n".repeat(1536);
    let too_long = "n".repeat(1537);
    let created = s
        .create_execution_with_node(&ctx, "wf", "1.0", json!({}), HashMap::new(), Some(&longest))
        .await;
    let owned = created.expect("the longest node id is accepted");
    let refused = s
        .create_execution_with_node(
            &ctx,
            "wf",
            "1.0",
            json!({}),
            HashMap::new(),
            Some(&too_long),
        )
        .await;
    assert_error!(
        refused,
        WorkflowError::InvalidDefinition(_),
        "create with an over-long node id"
    );
    h.control.backdate_heartbeat(&ctx, &id, 1000).await;
    let claimed = s
        .claim_stale_execution(&ctx, &id, &too_long, THRESHOLD, first_resume())
        .await;
    assert_error!(
        claimed,
        WorkflowError::InvalidDefinition(_),
        "claim with an over-long node id"
    );
    assert_error!(
        s.release_ownership(&ctx, &too_long).await,
        WorkflowError::InvalidDefinition(_),
        "release with an over-long node id"
    );
    let listed = s
        .list_executions_by_status(
            &ctx,
            vec![pending()],
            Some(&too_long),
            None,
            CursorPageRequest::first(10),
        )
        .await;
    assert_error!(
        listed,
        WorkflowError::InvalidDefinition(_),
        "node filter with an over-long node id"
    );
    // The refused calls changed nothing
    let on_node = all_executions(s, &ctx, vec![pending()], Some(&longest))
        .await
        .unwrap();
    assert_eq!(ids_of(&on_node), vec![owned]);
    s.claim_stale_execution(&ctx, &id, &longest, THRESHOLD, first_resume())
        .await
        .expect("the longest node id claims");
}

// ============================================================================
// Poison executions: the attempt counter and the backoff
// ============================================================================

/// A takeover is counted: the claim returns the new count and the execution reports it, with a
/// backoff that lies `BACKOFF` seconds after the refreshed heartbeat.
pub async fn a_claim_counts_the_attempt_and_sets_the_backoff(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let id = h.running_execution(&ctx, Some("dead-node")).await;
    let before = s.get_execution(&ctx, &id).await.unwrap();
    assert_eq!(
        (before.resume_attempts, before.not_before.is_none()),
        (0, true)
    );

    h.control.backdate_heartbeat(&ctx, &id, 1000).await;
    let attempts = s
        .claim_stale_execution(&ctx, &id, "node-a", THRESHOLD, first_resume())
        .await
        .unwrap();

    assert_eq!(attempts, 1);
    let claimed = s.get_execution(&ctx, &id).await.unwrap();
    assert_eq!(
        (claimed.resume_attempts, claimed.node_id.as_str()),
        (1, "node-a")
    );
    let not_before = claimed
        .not_before
        .expect("a claim sets the backoff")
        .seconds;
    let heartbeat = claimed
        .last_heartbeat
        .expect("a claim refreshes the heartbeat")
        .seconds;
    let wait = not_before - heartbeat;
    // SQL stamps both with the database clock, a second apart at most
    assert!(
        (BACKOFF as i64 - 2..=BACKOFF as i64 + 2).contains(&wait),
        "backoff of {wait} s"
    );
}

/// A backed-off execution is not listed as stale and cannot be claimed, even when its heartbeat
/// is older than the threshold; once the backoff has passed it is listed with its count and can
/// be claimed again.
pub async fn a_backed_off_execution_is_neither_listed_nor_claimable_until_the_backoff_passed(
    h: Harness,
) {
    let s = &*h.storage;
    let ctx = h.scope();
    let id = h.running_execution(&ctx, Some("dead-node")).await;
    h.control.backdate_heartbeat(&ctx, &id, 1000).await;
    s.claim_stale_execution(&ctx, &id, "node-a", THRESHOLD, first_resume())
        .await
        .unwrap();

    // Silent for longer than the threshold again, but inside the backoff
    h.control.age_row(&ctx, &id, THRESHOLD as i64 + 1).await;
    assert!(
        h.stale(&ctx, THRESHOLD, vec![running()]).await.is_empty(),
        "a backed-off row is listed"
    );
    let early = s
        .claim_stale_execution(&ctx, &id, "node-b", THRESHOLD, resume_after(1))
        .await;
    assert_error!(
        early,
        WorkflowError::ConcurrentUpdate(_),
        "claiming a backed-off execution"
    );
    let unchanged = s.get_execution(&ctx, &id).await.unwrap();
    assert_eq!(
        (unchanged.node_id.as_str(), unchanged.resume_attempts),
        ("node-a", 1)
    );

    h.control.age_row(&ctx, &id, BACKOFF as i64).await;
    let listed = h.stale(&ctx, THRESHOLD, vec![running()]).await;
    assert_eq!(listed.len(), 1, "a row past its backoff is listed");
    assert_eq!(
        (
            listed[0].1.execution_id.as_str(),
            listed[0].1.resume_attempts
        ),
        (id.as_str(), 1)
    );
    let again = s
        .claim_stale_execution(&ctx, &id, "node-b", THRESHOLD, resume_after(1))
        .await;
    assert_eq!(again.unwrap(), 2);
}

/// A claim made with an attempt count that is no longer the stored one loses: the caller read
/// an old row and another node has taken the execution over since.
pub async fn a_claim_with_a_stale_attempt_count_loses(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let id = h.running_execution(&ctx, Some("dead-node")).await;
    h.control.backdate_heartbeat(&ctx, &id, 1000).await;
    s.claim_stale_execution(&ctx, &id, "node-a", THRESHOLD, first_resume())
        .await
        .unwrap();
    h.control
        .age_row(&ctx, &id, THRESHOLD as i64 + BACKOFF as i64 + 1)
        .await;

    // The execution is stale and free, but this caller still believes it was never taken over
    let old = s
        .claim_stale_execution(&ctx, &id, "node-b", THRESHOLD, first_resume())
        .await;
    assert_error!(
        old,
        WorkflowError::ConcurrentUpdate(_),
        "claiming with an old count"
    );
    let exhaust = ClaimDecision::Exhausted {
        expected_attempts: 0,
        reason: "stale count",
    };
    let old_exhaustion = s
        .claim_stale_execution(&ctx, &id, "node-b", THRESHOLD, exhaust)
        .await;
    assert_error!(
        old_exhaustion,
        WorkflowError::ConcurrentUpdate(_),
        "exhausting with an old count"
    );
    let row = s.get_execution(&ctx, &id).await.unwrap();
    assert_eq!(
        (
            row.execution_status(),
            row.node_id.as_str(),
            row.resume_attempts
        ),
        (running(), "node-a", 1)
    );
    s.claim_stale_execution(&ctx, &id, "node-b", THRESHOLD, resume_after(1))
        .await
        .unwrap();
}

/// An exhausted execution is FAILED with the reason as its error, keeps its count, and is final:
/// never listed, never claimed again, not writable.
pub async fn an_exhausted_execution_is_failed_and_final(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let id = h.running_execution(&ctx, Some("dead-node")).await;
    h.control.backdate_heartbeat(&ctx, &id, 1000).await;
    for attempts in 0..2 {
        s.claim_stale_execution(&ctx, &id, "node-a", THRESHOLD, resume_after(attempts))
            .await
            .unwrap();
        h.control
            .age_row(&ctx, &id, THRESHOLD as i64 + BACKOFF as i64 + 1)
            .await;
    }

    let reason = "exceeded 2 resume attempts: boom";
    let exhaust = ClaimDecision::Exhausted {
        expected_attempts: 2,
        reason,
    };
    assert_eq!(
        s.claim_stale_execution(&ctx, &id, "node-b", THRESHOLD, exhaust)
            .await
            .unwrap(),
        2
    );

    let row = s.get_execution(&ctx, &id).await.unwrap();
    assert_eq!(
        row.execution_status(),
        ExecutionStatus::ExecutionStatusFailed
    );
    assert_eq!((row.error.as_str(), row.resume_attempts), (reason, 2));
    h.control.age_row(&ctx, &id, 10_000).await;
    assert!(h
        .stale(&ctx, THRESHOLD, vec![pending(), running()])
        .await
        .is_empty());
    let retry = s
        .claim_stale_execution(&ctx, &id, "node-b", THRESHOLD, resume_after(2))
        .await;
    assert_error!(
        retry,
        WorkflowError::ConcurrentUpdate(_),
        "claiming an exhausted execution"
    );
    let again = s
        .claim_stale_execution(&ctx, &id, "node-b", THRESHOLD, exhaust)
        .await;
    assert_error!(
        again,
        WorkflowError::ConcurrentUpdate(_),
        "exhausting twice"
    );
    let revive = s.update_execution_status(&ctx, &id, running()).await;
    assert_error!(
        revive,
        WorkflowError::ConcurrentUpdate(_),
        "writing a final execution"
    );
    // A node-filtered listing holds in-flight executions only
    assert!(all_executions(
        s,
        &ctx,
        vec![running(), ExecutionStatus::ExecutionStatusFailed],
        Some("dead-node")
    )
    .await
    .unwrap()
    .is_empty());
}

/// A claim decision the storage cannot hold (a delay of zero or above a year, a reason above
/// 2,048 bytes or with a NUL byte, which PostgreSQL cannot store) is `InvalidDefinition` and
/// leaves the row exactly as it was.
pub async fn unusable_claim_decisions_are_refused(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let id = h.running_execution(&ctx, Some("dead-node")).await;
    h.control.backdate_heartbeat(&ctx, &id, 1000).await;
    let before = s.get_execution(&ctx, &id).await.unwrap();
    let long = "x".repeat(2049);
    let refused = [
        ClaimDecision::Resume {
            expected_attempts: 0,
            retry_delay_secs: 0,
        },
        ClaimDecision::Resume {
            expected_attempts: 0,
            retry_delay_secs: 31_536_001,
        },
        ClaimDecision::Resume {
            expected_attempts: 0,
            retry_delay_secs: u64::MAX,
        },
        ClaimDecision::Exhausted {
            expected_attempts: 0,
            reason: &long,
        },
        ClaimDecision::Exhausted {
            expected_attempts: 0,
            reason: "boom\0after",
        },
        ClaimDecision::Exhausted {
            expected_attempts: 0,
            reason: "\0",
        },
    ];
    for decision in refused {
        let result = s
            .claim_stale_execution(&ctx, &id, "node-a", THRESHOLD, decision)
            .await;
        assert_error!(
            result,
            WorkflowError::InvalidDefinition(_),
            format!("{decision:?}")
        );
        assert_eq!(
            s.get_execution(&ctx, &id).await.unwrap(),
            before,
            "{decision:?} wrote"
        );
    }
    let longest = "x".repeat(2048);
    let exhaust = ClaimDecision::Exhausted {
        expected_attempts: 0,
        reason: &longest,
    };
    s.claim_stale_execution(&ctx, &id, "node-a", THRESHOLD, exhaust)
        .await
        .expect("the longest reason");
    assert_eq!(s.get_execution(&ctx, &id).await.unwrap().error, longest);
}

/// A graceful release resets the count and clears the backoff: the next claimer starts at zero
/// and does not wait.
pub async fn release_ownership_resets_the_count_and_the_backoff(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let id = h.running_execution(&ctx, Some("dead-node")).await;
    h.control.backdate_heartbeat(&ctx, &id, 1000).await;
    s.claim_stale_execution(&ctx, &id, "node-a", THRESHOLD, first_resume())
        .await
        .unwrap();
    assert_eq!(s.get_execution(&ctx, &id).await.unwrap().resume_attempts, 1);

    assert_eq!(s.release_ownership(&ctx, "node-a").await.unwrap(), 1);

    let released = s.get_execution(&ctx, &id).await.unwrap();
    assert_eq!(
        (released.resume_attempts, released.not_before.is_none()),
        (0, true)
    );
    assert_eq!(
        h.stale(&ctx, THRESHOLD, vec![running()]).await.len(),
        1,
        "stale at once, not backed off"
    );
    assert_eq!(
        s.claim_stale_execution(&ctx, &id, "node-b", THRESHOLD, first_resume())
            .await
            .unwrap(),
        1
    );
}

/// A heartbeat that arrives after the backoff resets the count and clears the backoff (the run
/// outlived it); one inside the backoff changes neither.
pub async fn a_heartbeat_after_the_backoff_resets_the_count(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let id = h.running_execution(&ctx, Some("dead-node")).await;
    h.control.backdate_heartbeat(&ctx, &id, 1000).await;
    s.claim_stale_execution(&ctx, &id, "node-a", THRESHOLD, first_resume())
        .await
        .unwrap();

    s.update_heartbeat(&ctx, &id, "node-a").await.unwrap();
    let early = s.get_execution(&ctx, &id).await.unwrap();
    assert_eq!(
        (early.resume_attempts, early.not_before.is_some()),
        (1, true),
        "a beat inside the backoff"
    );

    h.control.age_row(&ctx, &id, BACKOFF as i64 + 1).await;
    s.update_heartbeat(&ctx, &id, "node-a").await.unwrap();
    let late = s.get_execution(&ctx, &id).await.unwrap();
    assert_eq!(
        (late.resume_attempts, late.not_before.is_none()),
        (0, true),
        "a beat after the backoff"
    );
    assert_eq!(late.node_id, "node-a");
}

/// Three hundred backed-off executions, all older than a healthy one, do not hide it: the first
/// page of the scan holds the healthy row and nothing else.
pub async fn three_hundred_poison_rows_do_not_hide_a_healthy_row(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    for _ in 0..300 {
        let id = h.running_execution(&ctx, Some("dead-node")).await;
        h.control.backdate_heartbeat(&ctx, &id, 10_000).await;
        // A backoff far longer than the aging below keeps the row hidden
        let long_backoff = ClaimDecision::Resume {
            expected_attempts: 0,
            retry_delay_secs: 1_000_000,
        };
        s.claim_stale_execution(&ctx, &id, "node-a", THRESHOLD, long_backoff)
            .await
            .unwrap();
        h.control.age_row(&ctx, &id, 5_000).await;
    }
    let healthy = h.running_execution(&ctx, Some("dead-node")).await;
    h.control.backdate_heartbeat(&ctx, &healthy, 1_000).await;

    let scope = Some((ctx.tenant_id(), ctx.namespace()));
    let page = s
        .list_stale_executions(
            &recovery(),
            scope,
            THRESHOLD,
            vec![running()],
            CursorPageRequest::first(100),
        )
        .await
        .unwrap();

    let ids: Vec<&str> = page
        .items
        .iter()
        .map(|(_, e)| e.execution_id.as_str())
        .collect();
    assert_eq!(ids, vec![healthy.as_str()], "the poison rows fill no page");
    s.claim_stale_execution(&ctx, &healthy, "node-b", THRESHOLD, first_resume())
        .await
        .unwrap();
}

/// A row that becomes backed off between two pages (it was claimed and is silent again) is simply
/// not returned by the next page: no error, no repeat, no other row lost.
pub async fn a_page_token_survives_a_row_becoming_backed_off_between_pages(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let mut stale = Vec::new();
    for silent_for in [6000, 5000, 4000, 3000, 2000, 1000] {
        let id = h.running_execution(&ctx, Some("dead")).await;
        h.control.backdate_heartbeat(&ctx, &id, silent_for).await;
        stale.push(id);
    }
    let scope = Some((ctx.tenant_id(), ctx.namespace()));
    let proof = recovery();
    let scan = |page| s.list_stale_executions(&proof, scope, THRESHOLD, vec![running()], page);
    let first = scan(CursorPageRequest::first(2)).await.unwrap();
    let first_ids: Vec<String> = first
        .items
        .iter()
        .map(|(_, e)| e.execution_id.clone())
        .collect();
    assert_eq!(first_ids, stale[..2]);

    s.claim_stale_execution(&ctx, &stale[3], "new-node", THRESHOLD, first_resume())
        .await
        .unwrap();
    h.control
        .age_row(&ctx, &stale[3], THRESHOLD as i64 + 1)
        .await;

    let rest = collect_after(CursorPageRequest::following(2, first.next).unwrap(), scan)
        .await
        .unwrap();
    let rest_ids: Vec<String> = rest.iter().map(|(_, e)| e.execution_id.clone()).collect();
    let expected: Vec<String> = [&stale[2], &stale[4], &stale[5]]
        .map(String::clone)
        .to_vec();
    assert_eq!(
        rest_ids, expected,
        "the backed-off row is skipped, nothing else is lost or repeated"
    );
}

/// Of two concurrent exhaustions of one execution exactly one wins, the other is
/// `ConcurrentUpdate`, and the execution is FAILED once.
pub async fn of_two_concurrent_exhaustions_exactly_one_wins(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let id = h.running_execution(&ctx, Some("dead-node")).await;
    h.control.backdate_heartbeat(&ctx, &id, 1000).await;
    let exhaust = ClaimDecision::Exhausted {
        expected_attempts: 0,
        reason: "exceeded 0 resume attempts",
    };

    let (a, b) = tokio::join!(
        s.claim_stale_execution(&ctx, &id, "node-a", THRESHOLD, exhaust),
        s.claim_stale_execution(&ctx, &id, "node-b", THRESHOLD, exhaust)
    );

    let outcomes = [a, b];
    assert_eq!(
        outcomes.iter().filter(|r| r.is_ok()).count(),
        1,
        "{outcomes:?}"
    );
    let loser = outcomes
        .iter()
        .find_map(|r| r.as_ref().err())
        .expect("one exhaustion lost");
    assert!(
        matches!(loser, WorkflowError::ConcurrentUpdate(_)),
        "{loser:?}"
    );
    let row = s.get_execution(&ctx, &id).await.unwrap();
    assert_eq!(
        row.execution_status(),
        ExecutionStatus::ExecutionStatusFailed
    );
}

/// Another tenant, or another namespace of the same tenant, cannot claim or exhaust an
/// execution, learns nothing about it, and changes nothing.
pub async fn claims_and_exhaustions_respect_the_tenant_scope(h: Harness) {
    let s = &*h.storage;
    let owner = h.scope();
    let id = h.running_execution(&owner, Some("dead-node")).await;
    h.control.backdate_heartbeat(&owner, &id, 1000).await;
    let (other_tenant, other_namespace) = (h.scope(), h.sibling_namespace(&owner));
    let exhaust = ClaimDecision::Exhausted {
        expected_attempts: 0,
        reason: "not yours",
    };

    for intruder in [&other_tenant, &other_namespace] {
        let resumed = s
            .claim_stale_execution(intruder, &id, "node-x", THRESHOLD, first_resume())
            .await;
        assert_error!(
            resumed,
            WorkflowError::NotFound(_),
            "resuming a foreign execution"
        );
        let failed = s
            .claim_stale_execution(intruder, &id, "node-x", THRESHOLD, exhaust)
            .await;
        assert_error!(
            failed,
            WorkflowError::NotFound(_),
            "exhausting a foreign execution"
        );
    }

    let row = s.get_execution(&owner, &id).await.unwrap();
    assert_eq!(
        (
            row.execution_status(),
            row.node_id.as_str(),
            row.resume_attempts
        ),
        (running(), "dead-node", 0)
    );
    assert_eq!(h.stale(&owner, THRESHOLD, vec![running()]).await.len(), 1);
}

/// An exhaustion obeys the backoff like a resume: a backed-off execution is not failed, and the
/// refused write changes nothing; once the backoff has passed it can be.
pub async fn an_exhaustion_of_a_backed_off_row_is_refused_and_changes_nothing(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let id = h.running_execution(&ctx, Some("dead-node")).await;
    h.control.backdate_heartbeat(&ctx, &id, 1000).await;
    s.claim_stale_execution(&ctx, &id, "node-a", THRESHOLD, first_resume())
        .await
        .unwrap();
    h.control.age_row(&ctx, &id, THRESHOLD as i64 + 1).await;
    let before = s.get_execution(&ctx, &id).await.unwrap();
    assert!(before.not_before.is_some(), "the claim backed the row off");

    let exhaust = ClaimDecision::Exhausted {
        expected_attempts: 1,
        reason: "too early",
    };
    let early = s
        .claim_stale_execution(&ctx, &id, "node-b", THRESHOLD, exhaust)
        .await;
    assert_error!(
        early,
        WorkflowError::ConcurrentUpdate(_),
        "exhausting a backed-off execution"
    );
    assert_eq!(
        s.get_execution(&ctx, &id).await.unwrap(),
        before,
        "the refused exhaustion wrote"
    );

    h.control.age_row(&ctx, &id, BACKOFF as i64).await;
    assert_eq!(
        s.claim_stale_execution(&ctx, &id, "node-b", THRESHOLD, exhaust)
            .await
            .unwrap(),
        1
    );
    let failed = s.get_execution(&ctx, &id).await.unwrap();
    assert_eq!(
        (failed.execution_status(), failed.error.as_str()),
        (ExecutionStatus::ExecutionStatusFailed, "too early")
    );
}

/// A PENDING execution whose owner never started it and went silent is exhausted like a RUNNING
/// one: FAILED with the reason, no longer listed.
pub async fn a_pending_execution_can_be_exhausted(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let id = h.execution(&ctx, Some("dead-node")).await;
    h.control.backdate_heartbeat(&ctx, &id, 1000).await;
    assert_eq!(
        h.stale(&ctx, THRESHOLD, vec![pending()]).await.len(),
        1,
        "stale while PENDING"
    );

    let exhaust = ClaimDecision::Exhausted {
        expected_attempts: 0,
        reason: "exceeded 0 resume attempts",
    };
    assert_eq!(
        s.claim_stale_execution(&ctx, &id, "node-a", THRESHOLD, exhaust)
            .await
            .unwrap(),
        0
    );

    let row = s.get_execution(&ctx, &id).await.unwrap();
    assert_eq!(
        (row.execution_status(), row.error.as_str()),
        (
            ExecutionStatus::ExecutionStatusFailed,
            "exceeded 0 resume attempts"
        )
    );
    assert!(h
        .stale(&ctx, THRESHOLD, vec![pending(), running()])
        .await
        .is_empty());
}

/// An exhaustion CLEARS the owner: the node that last ran the execution fails its next
/// heartbeat with `ConcurrentUpdate` (its owner condition no longer matches), and the failure
/// reason keeps the why. Other nodes' heartbeats fail alike.
pub async fn an_exhaustion_clears_the_owner_so_the_last_owners_heartbeat_fails(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let id = h.running_execution(&ctx, Some("dead-node")).await;
    h.control.backdate_heartbeat(&ctx, &id, 1000).await;
    s.claim_stale_execution(&ctx, &id, "node-a", THRESHOLD, first_resume())
        .await
        .unwrap();
    s.update_heartbeat(&ctx, &id, "node-a")
        .await
        .expect("the owner beats before the exhaustion");
    h.control
        .age_row(&ctx, &id, THRESHOLD as i64 + BACKOFF as i64 + 1)
        .await;

    let exhaust = ClaimDecision::Exhausted {
        expected_attempts: 1,
        reason: "exceeded 1 resume attempts: boom",
    };
    s.claim_stale_execution(&ctx, &id, "node-b", THRESHOLD, exhaust)
        .await
        .unwrap();

    let row = s.get_execution(&ctx, &id).await.unwrap();
    assert_eq!(
        row.execution_status(),
        ExecutionStatus::ExecutionStatusFailed
    );
    assert!(
        row.node_id.is_empty(),
        "the exhausted execution still names {:?}",
        row.node_id
    );
    assert_eq!(row.error, "exceeded 1 resume attempts: boom");
    for node in ["node-a", "node-b"] {
        let beat = s.update_heartbeat(&ctx, &id, node).await;
        assert_error!(
            beat,
            WorkflowError::ConcurrentUpdate(_),
            format!("a heartbeat of {node} after the exhaustion")
        );
    }
}

/// A heartbeat and a claim of one stale execution exclude each other: a live owner's beat makes
/// the claim lose, a won claim makes the former owner's beat fail, and when they race exactly
/// one of the two succeeds and the row agrees with it.
pub async fn a_heartbeat_and_a_claim_exclude_each_other(h: Harness) {
    let s = &*h.storage;
    let ctx = h.scope();
    let id = h.running_execution(&ctx, Some("node-a")).await;

    h.control.backdate_heartbeat(&ctx, &id, 1000).await;
    s.update_heartbeat(&ctx, &id, "node-a").await.unwrap();
    let displaced = s
        .claim_stale_execution(&ctx, &id, "node-b", THRESHOLD, first_resume())
        .await;
    assert_error!(
        displaced,
        WorkflowError::ConcurrentUpdate(_),
        "claiming an execution that just beat"
    );

    h.control.backdate_heartbeat(&ctx, &id, 1000).await;
    let (beat, claim) = tokio::join!(
        s.update_heartbeat(&ctx, &id, "node-a"),
        s.claim_stale_execution(&ctx, &id, "node-b", THRESHOLD, first_resume())
    );

    assert_eq!(
        [beat.is_ok(), claim.is_ok()]
            .iter()
            .filter(|won| **won)
            .count(),
        1,
        "{beat:?} {claim:?}"
    );
    let row = s.get_execution(&ctx, &id).await.unwrap();
    if claim.is_ok() {
        assert_error!(
            beat,
            WorkflowError::ConcurrentUpdate(_),
            "the beat of the displaced owner"
        );
        assert_eq!((row.node_id.as_str(), row.resume_attempts), ("node-b", 1));
    } else {
        assert_error!(
            claim,
            WorkflowError::ConcurrentUpdate(_),
            "the claim against a beat"
        );
        assert_eq!((row.node_id.as_str(), row.resume_attempts), ("node-a", 0));
    }
}

/// Calls `$run!(scenario, ...)` with every conformance scenario.
macro_rules! storage_scenarios {
    ($run:ident) => {
        $run!(
            unusable_scopes_are_refused_by_every_method,
            unusable_definition_keys_are_invalid_definitions,
            definitions_are_scoped_versioned_and_replaced_by_save,
            deleting_a_referenced_definition_is_refused_and_deletes_nothing,
            definition_prefix_is_literal_and_case_sensitive_and_ordered,
            execution_state_round_trips,
            labels_are_stored_and_returned_by_every_read,
            optimistic_version_checks_report_conflicts,
            heartbeats_are_accepted_from_the_owner_only,
            status_listing_is_oldest_first_deduplicated_and_filtered_by_node,
            other_scopes_see_and_change_nothing,
            step_history_keeps_creation_order_and_step_state,
            signals_are_consumed_once_in_arrival_order_per_name,
            stale_scan_returns_only_pending_and_running_once_longest_silent_first,
            exactly_one_of_two_claims_wins,
            an_execution_without_a_heartbeat_is_as_stale_as_its_last_update,
            release_ownership_frees_running_executions_of_the_node,
            a_closed_step_execution_is_not_written_again,
            a_final_execution_is_not_written_again,
            definitions_with_repeated_step_ids_are_refused,
            an_unreadable_history_row_fails_the_read_naming_it,
            labels_are_returned_across_the_lookup_batch_boundary,
            every_list_pages_exactly_at_the_boundaries,
            empty_lists_are_one_empty_page_without_a_next_token,
            limits_outside_the_allowed_range_and_bad_tokens_are_rejected,
            a_token_of_another_tenant_or_namespace_is_rejected,
            a_forged_token_of_the_same_scope_only_moves_the_sweep,
            tokens_that_do_not_fit_the_query_are_invalid_arguments,
            a_multi_status_listing_is_one_merged_order_across_status_boundaries,
            a_node_filtered_listing_pages_in_creation_order_beyond_three_rows,
            heartbeats_between_pages_do_not_move_rows_in_a_node_or_status_listing,
            a_status_change_between_pages_neither_repeats_nor_loses_a_row,
            a_stale_scan_pages_through_rows_with_equal_heartbeats_in_id_order,
            a_name_filter_that_removes_most_rows_still_pages_exactly,
            the_definition_filter_pages_in_full_pages,
            the_step_history_is_ordered_by_step_execution_id,
            rows_inserted_before_and_after_the_cursor_neither_repeat_nor_gap,
            a_row_claimed_between_pages_is_dropped_and_nothing_else_is_lost,
            the_stale_scan_pages_across_tenants,
            paged_order_equals_the_single_page_order,
            release_ownership_releases_more_executions_than_one_page_holds,
            a_control_character_or_a_bad_id_byte_in_a_token_is_malformed,
            definition_ids_list_in_byte_order_by_construction,
            a_node_filtered_listing_holds_in_flight_executions_only,
            an_over_long_node_id_is_refused_and_the_longest_allowed_works,
            a_claim_counts_the_attempt_and_sets_the_backoff,
            a_backed_off_execution_is_neither_listed_nor_claimable_until_the_backoff_passed,
            a_claim_with_a_stale_attempt_count_loses,
            an_exhausted_execution_is_failed_and_final,
            unusable_claim_decisions_are_refused,
            release_ownership_resets_the_count_and_the_backoff,
            a_heartbeat_after_the_backoff_resets_the_count,
            three_hundred_poison_rows_do_not_hide_a_healthy_row,
            a_page_token_survives_a_row_becoming_backed_off_between_pages,
            of_two_concurrent_exhaustions_exactly_one_wins,
            claims_and_exhaustions_respect_the_tenant_scope,
            an_exhaustion_of_a_backed_off_row_is_refused_and_changes_nothing,
            a_pending_execution_can_be_exhausted,
            an_exhaustion_clears_the_owner_so_the_last_owners_heartbeat_fails,
            a_heartbeat_and_a_claim_exclude_each_other
        );
    };
}
pub(crate) use storage_scenarios;
