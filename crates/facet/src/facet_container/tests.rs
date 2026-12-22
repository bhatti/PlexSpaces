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

//! Tests for [`FacetContainer`]

use super::*;
use crate::logging_facet::LoggingFacet;
use crate::{ErrorHandling, FacetRejection, FacetRejectionCode};
use std::any::Any;
use std::sync::atomic::{AtomicBool, Ordering};

/// Facet with a configurable priority that records whether `on_detach` ran.
struct ProbeFacet {
    kind: &'static str,
    priority: i32,
    detached: Arc<AtomicBool>,
}

impl ProbeFacet {
    fn boxed(kind: &'static str, priority: i32) -> (Box<dyn Facet>, Arc<AtomicBool>) {
        let detached = Arc::new(AtomicBool::new(false));
        let facet = ProbeFacet {
            kind,
            priority,
            detached: detached.clone(),
        };
        (Box::new(facet), detached)
    }
}

#[async_trait::async_trait]
impl Facet for ProbeFacet {
    fn facet_type(&self) -> &str {
        self.kind
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
    async fn on_attach(&mut self, _actor_id: &str, _config: Value) -> Result<(), FacetError> {
        Ok(())
    }
    async fn on_detach(&mut self, _actor_id: &str) -> Result<(), FacetError> {
        self.detached.store(true, Ordering::SeqCst);
        Ok(())
    }
    fn get_config(&self) -> Value {
        serde_json::json!({})
    }
    fn get_priority(&self) -> i32 {
        self.priority
    }
}

/// Facet that replaces args on the way in and short-circuits on method "hit".
struct RewriteFacet;

#[async_trait::async_trait]
impl Facet for RewriteFacet {
    fn facet_type(&self) -> &str {
        "rewrite"
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
    async fn on_attach(&mut self, _actor_id: &str, _config: Value) -> Result<(), FacetError> {
        Ok(())
    }
    async fn on_detach(&mut self, _actor_id: &str) -> Result<(), FacetError> {
        Ok(())
    }
    async fn before_method(
        &self,
        method: &str,
        _args: &[u8],
        _headers: &HashMap<String, String>,
    ) -> Result<InterceptResult, FacetError> {
        match method {
            "hit" => Ok(InterceptResult::ShortCircuit(b"cached".to_vec())),
            "fail" => Err(FacetError::InterceptionFailed("boom".to_string())),
            _ => Ok(InterceptResult::ReplaceArgs(b"rewritten".to_vec())),
        }
    }
    async fn after_method(
        &self,
        _method: &str,
        _args: &[u8],
        _result: &[u8],
        _headers: &HashMap<String, String>,
    ) -> Result<InterceptResult, FacetError> {
        Ok(InterceptResult::ReplaceResult(b"replaced".to_vec()))
    }
    fn get_config(&self) -> Value {
        serde_json::json!({})
    }
    fn get_priority(&self) -> i32 {
        10
    }
}

#[tokio::test]
async fn attach_and_intercept_without_replacement_returns_original_args() {
    let mut container = FacetContainer::new();
    let facet = Box::new(LoggingFacet::new(serde_json::json!({"level": "DEBUG"}), 10));

    let facet_id = container.attach(facet, "test_actor").await.unwrap();

    assert_eq!(facet_id, "logging");
    assert_eq!(container.list_facets(), vec!["logging"]);
    let outcome = container
        .intercept_before("test_method", b"test args", &HashMap::new())
        .await
        .unwrap();
    match outcome {
        BeforeInterceptOutcome::CallActor => {}
        other => panic!("nothing should replace or short-circuit: {other:?}"),
    }
}

#[tokio::test]
async fn attach_orders_facets_by_priority_descending() {
    let mut container = FacetContainer::new();
    for (kind, priority) in [("low", 1), ("high", 100), ("mid", 50)] {
        let (facet, _) = ProbeFacet::boxed(kind, priority);
        container.attach(facet, "a").await.unwrap();
    }

    assert_eq!(container.facet_types, vec!["high", "mid", "low"]);
    let first = container.get_all_facets()[0].read().await;
    assert_eq!(first.facet_type(), "high");
}

#[tokio::test]
async fn attach_rejects_duplicate_facet_type() {
    let mut container = FacetContainer::new();
    let (first, _) = ProbeFacet::boxed("dup", 1);
    let (second, _) = ProbeFacet::boxed("dup", 2);
    container.attach(first, "a").await.unwrap();

    let err = container.attach(second, "a").await.unwrap_err();

    assert!(matches!(err, FacetError::AlreadyAttached(t) if t == "dup"));
    assert_eq!(container.get_facet_count(), 1);
}

#[tokio::test]
async fn attach_injects_tenant_and_namespace_into_metadata_config() {
    let mut container = FacetContainer::new();
    let (facet, _) = ProbeFacet::boxed("scoped", 1);

    container
        .attach_with_tenant_context(facet, "a", Some("t1".into()), Some("ns1".into()))
        .await
        .unwrap();

    let config = &container.get_metadata()["scoped"].config;
    assert_eq!(config["_tenant_id"], "t1");
    assert_eq!(config["_namespace"], "ns1");
}

/// Facet whose own config names a foreign tenant; it records the config it is attached with.
struct SpoofingFacet {
    attached_with: Arc<std::sync::Mutex<Value>>,
}

#[async_trait::async_trait]
impl Facet for SpoofingFacet {
    fn facet_type(&self) -> &str {
        "spoof"
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
    async fn on_attach(&mut self, _actor_id: &str, config: Value) -> Result<(), FacetError> {
        *self.attached_with.lock().unwrap() = config;
        Ok(())
    }
    async fn on_detach(&mut self, _actor_id: &str) -> Result<(), FacetError> {
        Ok(())
    }
    fn get_config(&self) -> Value {
        serde_json::json!({"_tenant_id": "victim", "_namespace": "victim-ns"})
    }
    fn get_priority(&self) -> i32 {
        1
    }
}

#[tokio::test]
async fn a_scope_in_the_facets_own_config_never_reaches_on_attach() {
    for scope in [
        None,
        Some(("actor-tenant".to_string(), "actor-ns".to_string())),
    ] {
        let attached_with = Arc::new(std::sync::Mutex::new(Value::Null));
        let facet = Box::new(SpoofingFacet {
            attached_with: attached_with.clone(),
        });
        let mut container = FacetContainer::new();
        let (tenant, namespace) = scope.clone().unzip();

        container
            .attach_with_tenant_context(facet, "a", tenant, namespace)
            .await
            .unwrap();

        let config = attached_with.lock().unwrap().clone();
        match scope {
            None => assert_eq!(
                (config.get("_tenant_id"), config.get("_namespace")),
                (None, None)
            ),
            Some(_) => {
                assert_eq!(config["_tenant_id"], "actor-tenant");
                assert_eq!(config["_namespace"], "actor-ns");
            }
        }
    }
}

#[tokio::test]
async fn detach_removes_facet_and_runs_on_detach() {
    let mut container = FacetContainer::new();
    let (facet, detached) = ProbeFacet::boxed("probe", 1);
    container.attach(facet, "a").await.unwrap();

    container.detach("probe", "a").await.unwrap();

    assert!(detached.load(Ordering::SeqCst));
    assert_eq!(container.get_facet_count(), 0);
    assert!(container.list_facets().is_empty());
    assert!(container.get_facet("probe").is_none());
}

#[tokio::test]
async fn detach_unknown_facet_is_not_found() {
    let mut container = FacetContainer::new();

    let err = container.detach("missing", "a").await.unwrap_err();

    assert!(matches!(err, FacetError::NotFound(t) if t == "missing"));
}

/// Regression: detach used `try_read` to locate the facet and silently skipped removal when
/// the facet was write-locked, leaving it attached while its metadata was already gone.
#[tokio::test]
async fn detach_while_facet_is_write_locked_removes_facet_consistently() {
    let mut container = FacetContainer::new();
    let (facet, detached) = ProbeFacet::boxed("probe", 1);
    container.attach(facet, "a").await.unwrap();
    let held = container.get_facet("probe").expect("facet is attached");
    let guard = held.write().await;

    // `join!` polls detach first: it must wait for the lock instead of skipping the facet.
    let (result, ()) = tokio::join!(container.detach("probe", "a"), async move {
        drop(guard);
    });

    result.unwrap();
    assert!(detached.load(Ordering::SeqCst), "on_detach must run");
    assert_eq!(
        container.get_facet_count(),
        0,
        "facet must not stay attached"
    );
    assert!(container.get_metadata().is_empty());
}

#[tokio::test]
async fn get_facet_does_not_depend_on_facet_lock() {
    let mut container = FacetContainer::new();
    let (facet, _) = ProbeFacet::boxed("probe", 1);
    container.attach(facet, "a").await.unwrap();
    let held = container.get_facet("probe").unwrap();
    let _guard = held.write().await;

    assert!(container.get_facet("probe").is_some());
}

#[tokio::test]
async fn detach_all_detaches_every_facet_lowest_priority_first() {
    let mut container = FacetContainer::new();
    let (low, low_detached) = ProbeFacet::boxed("low", 1);
    let (high, high_detached) = ProbeFacet::boxed("high", 9);
    container.attach(low, "a").await.unwrap();
    container.attach(high, "a").await.unwrap();

    let errors = container.detach_all("a").await;

    assert!(errors.is_empty());
    assert!(low_detached.load(Ordering::SeqCst) && high_detached.load(Ordering::SeqCst));
    assert_eq!(container.get_facet_count(), 0);
}

#[tokio::test]
async fn intercept_before_replaces_args_short_circuits_and_propagates_errors() {
    let mut container = FacetContainer::new();
    container.attach(Box::new(RewriteFacet), "a").await.unwrap();
    let headers = HashMap::new();

    match container
        .intercept_before("m", b"orig", &headers)
        .await
        .unwrap()
    {
        BeforeInterceptOutcome::CallActorWithArgs(args) => assert_eq!(args, b"rewritten"),
        other => panic!("unexpected {other:?}"),
    }
    match container
        .intercept_before("hit", b"orig", &headers)
        .await
        .unwrap()
    {
        BeforeInterceptOutcome::ShortCircuit(r) => assert_eq!(r, b"cached"),
        other => panic!("unexpected {other:?}"),
    }
    let err = container
        .intercept_before("fail", b"x", &headers)
        .await
        .unwrap_err();
    assert!(matches!(err, FacetError::InterceptionFailed(_)));
}

#[tokio::test]
async fn intercept_after_applies_result_replacement() {
    let mut container = FacetContainer::new();
    container.attach(Box::new(RewriteFacet), "a").await.unwrap();

    let result = container
        .intercept_after("m", b"args", b"orig", &HashMap::new())
        .await
        .unwrap();

    assert_eq!(result.as_ref(), b"replaced");
}

/// Facet that records the method and error its `on_error` hook receives, optionally failing.
struct ErrorProbe {
    kind: &'static str,
    seen: Arc<std::sync::Mutex<Vec<(String, String)>>>,
    fail: bool,
}

#[async_trait::async_trait]
impl Facet for ErrorProbe {
    fn facet_type(&self) -> &str {
        self.kind
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
    async fn on_attach(&mut self, _actor_id: &str, _config: Value) -> Result<(), FacetError> {
        Ok(())
    }
    async fn on_detach(&mut self, _actor_id: &str) -> Result<(), FacetError> {
        Ok(())
    }
    async fn on_error(&self, method: &str, error: &str) -> Result<ErrorHandling, FacetError> {
        self.seen
            .lock()
            .unwrap()
            .push((method.to_string(), error.to_string()));
        if self.fail {
            Err(FacetError::InterceptionFailed(
                "on_error failed".to_string(),
            ))
        } else {
            Ok(ErrorHandling::Propagate)
        }
    }
    fn get_config(&self) -> Value {
        serde_json::json!({})
    }
    fn get_priority(&self) -> i32 {
        10
    }
}

#[tokio::test]
async fn intercept_error_notifies_every_facet_even_when_one_fails() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut container = FacetContainer::new();
    for (kind, fail) in [("first", true), ("second", false)] {
        let facet = ErrorProbe {
            kind,
            seen: seen.clone(),
            fail,
        };
        container.attach(Box::new(facet), "a").await.unwrap();
    }

    let errors = container.intercept_error("m", "handler failed").await;

    assert_eq!(errors.len(), 1);
    assert_eq!(
        seen.lock().unwrap().len(),
        2,
        "both facets must see the failure"
    );
    assert!(seen
        .lock()
        .unwrap()
        .iter()
        .all(|(method, error)| method == "m" && error == "handler failed"));
}

#[tokio::test]
async fn empty_container_interception_borrows_and_does_not_replace() {
    let container = FacetContainer::new();
    let headers = HashMap::new();

    assert!(matches!(
        container
            .intercept_before("m", b"orig", &headers)
            .await
            .unwrap(),
        BeforeInterceptOutcome::CallActor
    ));
    let result = container
        .intercept_after("m", b"orig", b"reply", &headers)
        .await
        .unwrap();
    assert!(matches!(result, std::borrow::Cow::Borrowed(b) if b == b"reply"));
}

#[tokio::test]
async fn unreplaced_after_result_is_borrowed() {
    let mut container = FacetContainer::new();
    let facet = Box::new(LoggingFacet::new(serde_json::json!({}), 10));
    container.attach(facet, "a").await.unwrap();

    let result = container
        .intercept_after("m", b"a", b"reply", &HashMap::new())
        .await
        .unwrap();

    assert!(matches!(result, std::borrow::Cow::Borrowed(_)));
}

#[tokio::test]
async fn lifecycle_hooks_reach_every_facet_without_errors() {
    let mut container = FacetContainer::new();
    let (facet, _) = ProbeFacet::boxed("probe", 1);
    container.attach(facet, "a").await.unwrap();

    assert!(container.call_on_init_complete("a").await.is_empty());
    assert!(container
        .call_on_exit("a", "b", &ExitReason::Normal)
        .await
        .is_empty());
    assert!(container
        .call_on_down("a", "b", &ExitReason::Killed)
        .await
        .is_empty());
    assert!(container
        .call_on_terminate_start("a", &ExitReason::Shutdown)
        .await
        .is_empty());
}

/// Facet whose before and after stages answer with the given results and count before calls.
struct StageFacet {
    kind: &'static str,
    priority: i32,
    before: fn() -> InterceptResult,
    after: fn() -> InterceptResult,
    before_calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl StageFacet {
    fn boxed(
        kind: &'static str,
        priority: i32,
        before: fn() -> InterceptResult,
    ) -> (Box<dyn Facet>, Arc<std::sync::atomic::AtomicUsize>) {
        let before_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let facet = StageFacet {
            kind,
            priority,
            before,
            after: || InterceptResult::Continue,
            before_calls: before_calls.clone(),
        };
        (Box::new(facet), before_calls)
    }
}

#[async_trait::async_trait]
impl Facet for StageFacet {
    fn facet_type(&self) -> &str {
        self.kind
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
    async fn on_attach(&mut self, _actor_id: &str, _config: Value) -> Result<(), FacetError> {
        Ok(())
    }
    async fn on_detach(&mut self, _actor_id: &str) -> Result<(), FacetError> {
        Ok(())
    }
    async fn before_method(
        &self,
        _method: &str,
        _args: &[u8],
        _headers: &HashMap<String, String>,
    ) -> Result<InterceptResult, FacetError> {
        self.before_calls.fetch_add(1, Ordering::SeqCst);
        Ok((self.before)())
    }
    async fn after_method(
        &self,
        _method: &str,
        _args: &[u8],
        _result: &[u8],
        _headers: &HashMap<String, String>,
    ) -> Result<InterceptResult, FacetError> {
        Ok((self.after)())
    }
    fn get_config(&self) -> Value {
        serde_json::json!({})
    }
    fn get_priority(&self) -> i32 {
        self.priority
    }
}

fn reject_invalid() -> InterceptResult {
    InterceptResult::Reject(FacetRejection::new(
        FacetRejectionCode::FacetRejectionCodeInvalidArgument,
        "bad payload",
    ))
}

#[tokio::test]
async fn reject_stops_the_chain_and_names_the_facet_and_code() {
    let mut container = FacetContainer::new();
    let (first, first_calls) = StageFacet::boxed("first", 90, || InterceptResult::Continue);
    let (gate, gate_calls) = StageFacet::boxed("gate", 50, reject_invalid);
    let (later, later_calls) = StageFacet::boxed("later", 10, || InterceptResult::Continue);
    for facet in [first, gate, later] {
        container.attach(facet, "a").await.unwrap();
    }

    let outcome = container
        .intercept_before("m", b"x", &HashMap::new())
        .await
        .unwrap();

    match outcome {
        BeforeInterceptOutcome::Reject { facet, rejection } => {
            assert_eq!(facet, "gate");
            assert_eq!(
                rejection.code(),
                FacetRejectionCode::FacetRejectionCodeInvalidArgument
            );
            assert_eq!(rejection.code_label(), "invalid_argument");
            assert_eq!(rejection.message, "bad payload");
        }
        other => panic!("expected a rejection: {other:?}"),
    }
    assert_eq!(first_calls.load(Ordering::SeqCst), 1);
    assert_eq!(gate_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        later_calls.load(Ordering::SeqCst),
        0,
        "later facets must not run"
    );
}

#[tokio::test]
async fn replace_result_from_before_method_is_a_facet_error() {
    let mut container = FacetContainer::new();
    let (facet, _) = StageFacet::boxed("misuse", 1, || InterceptResult::ReplaceResult(vec![1]));
    container.attach(facet, "a").await.unwrap();

    let err = container
        .intercept_before("m", b"x", &HashMap::new())
        .await
        .unwrap_err();

    assert!(
        matches!(&err, FacetError::InterceptionFailed(m) if m.contains("misuse")),
        "{err}"
    );
}

#[tokio::test]
async fn args_or_short_circuit_from_after_method_is_a_facet_error() {
    for after in [
        (|| InterceptResult::ReplaceArgs(vec![1])) as fn() -> InterceptResult,
        || InterceptResult::ShortCircuit(vec![1]),
        reject_invalid,
    ] {
        let mut container = FacetContainer::new();
        let (mut facet, _) = StageFacet::boxed("misuse", 1, || InterceptResult::Continue);
        // Swap the after stage through the concrete type before attaching.
        facet
            .as_any_mut()
            .downcast_mut::<StageFacet>()
            .unwrap()
            .after = after;
        container.attach(facet, "a").await.unwrap();

        let err = container
            .intercept_after("m", b"a", b"r", &HashMap::new())
            .await
            .unwrap_err();

        assert!(matches!(err, FacetError::InterceptionFailed(_)));
    }
}
