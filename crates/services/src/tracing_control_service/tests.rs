// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

use super::*;
use plexspaces_actor::TracingGate;
use plexspaces_proto::admin::v1::tracing_control_service_server::TracingControlService;
use plexspaces_proto::admin::v1::{
    DisableTracingRequest, EnableTracingRequest, GetTracingStatusRequest, TracingTarget,
};
use tonic::Request;

#[test]
fn test_default_disabled() {
    let svc = TracingControlServiceImpl::new();
    assert!(!svc.is_enabled("Counter", "tenant/ns/Counter/abc"));
}

#[tokio::test]
async fn test_enable_global() {
    let svc = TracingControlServiceImpl::new();
    svc.enable_tracing(Request::new(EnableTracingRequest {
        request_id: "r1".into(),
        target: TracingTarget::TracingTargetAll as i32,
        ..Default::default()
    }))
    .await
    .unwrap();
    assert!(svc.is_enabled("Counter", "tenant/ns/Counter/abc"));
}

#[tokio::test]
async fn test_enable_actor_type() {
    let svc = TracingControlServiceImpl::new();
    svc.enable_tracing(Request::new(EnableTracingRequest {
        request_id: "r1".into(),
        target: TracingTarget::TracingTargetActorType as i32,
        actor_type: "Counter".into(),
        ..Default::default()
    }))
    .await
    .unwrap();
    assert!(svc.is_enabled("Counter", "tenant/ns/Counter/abc"));
    assert!(!svc.is_enabled("Other", "tenant/ns/Other/abc"));
}

#[tokio::test]
async fn test_enable_actor_id_overrides_type() {
    let svc = TracingControlServiceImpl::new();
    // Disable type, but enable specific id
    svc.enable_tracing(Request::new(EnableTracingRequest {
        request_id: "r1".into(),
        target: TracingTarget::TracingTargetActorId as i32,
        actor_id: "tenant/ns/Counter/specific".into(),
        ..Default::default()
    }))
    .await
    .unwrap();
    assert!(svc.is_enabled("Counter", "tenant/ns/Counter/specific"));
    assert!(!svc.is_enabled("Counter", "tenant/ns/Counter/other"));
}

#[tokio::test]
async fn test_disable_clears_all() {
    let svc = TracingControlServiceImpl::new();
    svc.enable_tracing(Request::new(EnableTracingRequest {
        request_id: "r1".into(),
        target: TracingTarget::TracingTargetAll as i32,
        ..Default::default()
    }))
    .await
    .unwrap();
    svc.disable_tracing(Request::new(DisableTracingRequest {
        request_id: "r2".into(),
        target: TracingTarget::TracingTargetAll as i32,
        ..Default::default()
    }))
    .await
    .unwrap();
    assert!(!svc.is_enabled("Counter", "tenant/ns/Counter/abc"));
}

/// Disabling a specific actor type must suppress it even when global tracing is on.
///
/// Before the fix, `disable_tracing(ACTOR_TYPE)` called `.remove()` which deleted
/// the DashMap entry. When `is_enabled()` then fell through to `global_enabled=true`
/// the suppress had no effect. The fix uses `.insert(type, false)`.
#[tokio::test]
async fn test_disable_actor_type_suppresses_when_global_on() {
    let svc = TracingControlServiceImpl::new();
    // Turn global on.
    svc.enable_tracing(Request::new(EnableTracingRequest {
        request_id: "e1".into(),
        target: TracingTarget::TracingTargetAll as i32,
        ..Default::default()
    }))
    .await
    .unwrap();
    assert!(svc.is_enabled("Sensitive", "ns/Sensitive/x"));

    // Suppress just this type.
    svc.disable_tracing(Request::new(DisableTracingRequest {
        request_id: "d1".into(),
        target: TracingTarget::TracingTargetActorType as i32,
        actor_type: "Sensitive".into(),
        ..Default::default()
    }))
    .await
    .unwrap();
    assert!(
        !svc.is_enabled("Sensitive", "ns/Sensitive/x"),
        "per-type suppress must override global=true"
    );
    assert!(
        svc.is_enabled("Other", "ns/Other/y"),
        "unaffected types must remain enabled"
    );
}

/// Same as above but for actor-id granularity.
#[tokio::test]
async fn test_disable_actor_id_suppresses_when_global_on() {
    let svc = TracingControlServiceImpl::new();
    svc.enable_tracing(Request::new(EnableTracingRequest {
        request_id: "e1".into(),
        target: TracingTarget::TracingTargetAll as i32,
        ..Default::default()
    }))
    .await
    .unwrap();

    svc.disable_tracing(Request::new(DisableTracingRequest {
        request_id: "d1".into(),
        target: TracingTarget::TracingTargetActorId as i32,
        actor_id: "ns/Actor/quiet-one".into(),
        ..Default::default()
    }))
    .await
    .unwrap();
    assert!(
        !svc.is_enabled("Actor", "ns/Actor/quiet-one"),
        "per-id suppress must override global=true"
    );
    assert!(
        svc.is_enabled("Actor", "ns/Actor/loud-one"),
        "other ids must remain enabled"
    );
}

#[tokio::test]
async fn test_get_status_returns_entries() {
    let svc = TracingControlServiceImpl::new();
    svc.enable_tracing(Request::new(EnableTracingRequest {
        request_id: "r1".into(),
        target: TracingTarget::TracingTargetActorType as i32,
        actor_type: "Counter".into(),
        ..Default::default()
    }))
    .await
    .unwrap();
    let resp = svc
        .get_tracing_status(Request::new(GetTracingStatusRequest {
            request_id: "r2".into(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert!(!resp.global_enabled);
    assert_eq!(resp.entries.len(), 1);
    assert_eq!(resp.entries[0].value, "Counter");
    assert!(resp.entries[0].enabled);
}
