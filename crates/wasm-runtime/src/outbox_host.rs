// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Shared outbox host logic for WASM actors.
// Uses the core ConcurrencyLimiter (AIMD) from `plexspaces_channel::outbox` and compute_backoff
// from plexspaces-common — the same flow control that embedded Rust actors get. Limiter, stats
// and metrics live in the actor's [`ScopeOutbox`], shared by all actors of its tenant/namespace.

use crate::host_functions::HostFunctions;
use crate::outbox_scopes::ScopeOutbox;
use plexspaces_common::retry::compute_backoff;
use plexspaces_channel::outbox::RESOURCE_EXHAUSTED;
use plexspaces_proto::v1::common::ConflictResolutionPolicy;

const DEFAULT_MAX_RETRIES: u32 = 3;

/// Parse a WASM guest string into the proto wire value for ConflictResolutionPolicy.
pub fn parse_conflict_resolution(s: &str) -> i32 {
    if s == "overwrite" {
        ConflictResolutionPolicy::ConflictResolutionPolicyOverwrite as i32
    } else {
        ConflictResolutionPolicy::ConflictResolutionPolicyKeepOriginal as i32
    }
}

/// Dispatch messages to target actors with AIMD concurrency control.
///
/// Uses the core `ConcurrencyLimiter` from `plexspaces_channel::outbox` for adaptive rate control.
/// On RESOURCE_EXHAUSTED: halves the concurrency limit and retries with exponential backoff.
/// On success: increments the limit by 1 (additive increase).
/// Any other delivery error is permanent: the message is rejected without a retry and without
/// touching the limit, since it says nothing about downstream congestion.
///
/// Returns a JSON object with the `accepted` and `rejected` counts and the scope's `aimd_limit`.
pub async fn outbox_dispatch_impl(
    host_functions: &HostFunctions,
    outbox: &ScopeOutbox,
    retry_policy: &plexspaces_proto::common::v1::RetryPolicy,
    actor_id: &str,
    target_actor_ids: &[String],
    payload: &[u8],
    message_type: &str,
    idempotency_key: &str,
    conflict_resolution: &str,
) -> Result<String, String> {
    outbox.record_dispatch();

    let msg_type = if message_type.is_empty() {
        "cast"
    } else {
        message_type
    };
    let conflict_resolution_i32 = parse_conflict_resolution(conflict_resolution);

    let total = target_actor_ids.len() as u64;
    let mut accepted: u64 = 0;

    for target_id in target_actor_ids {
        let delivered = dispatch_single(
            host_functions,
            outbox,
            retry_policy,
            actor_id,
            target_id,
            msg_type,
            payload,
            idempotency_key,
            conflict_resolution_i32,
        )
        .await;
        if delivered {
            accepted += 1;
        }
    }

    let rejected = total - accepted;
    outbox.record_outcome(total, accepted);

    Ok(serde_json::json!({
        "accepted": accepted,
        "rejected": rejected,
        "aimd_limit": outbox.limiter.current_limit(),
    })
    .to_string())
}

async fn dispatch_single(
    host_functions: &HostFunctions,
    outbox: &ScopeOutbox,
    retry_policy: &plexspaces_proto::common::v1::RetryPolicy,
    actor_id: &str,
    target_id: &str,
    msg_type: &str,
    payload: &[u8],
    idempotency_key: &str,
    conflict_resolution_i32: i32,
) -> bool {
    let max_retries = if retry_policy.max_attempts > 0 {
        retry_policy.max_attempts
    } else {
        DEFAULT_MAX_RETRIES
    };

    for attempt in 0..=max_retries {
        let Some(permit) = outbox.limiter.try_acquire() else {
            // At AIMD capacity: wait for in-flight sends to finish, then try again.
            if attempt == max_retries {
                return false;
            }
            outbox.record_limiter_wait();
            tokio::time::sleep(retry_backoff(retry_policy, attempt)).await;
            continue;
        };

        match host_functions
            .send_message_ex(
                actor_id,
                target_id,
                msg_type,
                payload,
                idempotency_key,
                conflict_resolution_i32,
            )
            .await
        {
            Ok(()) => {
                outbox.limiter.on_success(permit);
                return true;
            }
            Err(e) if e.contains(RESOURCE_EXHAUSTED) => {
                outbox.limiter.on_rejection(permit);
                outbox.record_backpressure();
                if attempt == max_retries {
                    return false;
                }
                tokio::time::sleep(retry_backoff(retry_policy, attempt)).await;
            }
            Err(e) => {
                // Not a congestion signal: release the permit without touching the limit.
                drop(permit);
                tracing::warn!(
                    target_id = %target_id,
                    error = %e,
                    "outbox_dispatch: delivery failed"
                );
                return false;
            }
        }
    }
    false
}

/// Backoff before retry number `attempt + 1`; `compute_backoff` counts retries from 1.
fn retry_backoff(
    retry_policy: &plexspaces_proto::common::v1::RetryPolicy,
    attempt: u32,
) -> std::time::Duration {
    compute_backoff(retry_policy, attempt + 1, &mut rand::thread_rng())
}

/// Return the outbox stats of the caller's scope as JSON, labelled with `dispatcher_id`.
///
/// Counts are cumulative since the scope's outbox state was created and cover only the caller's
/// tenant/namespace.
pub fn outbox_status_impl(dispatcher_id: &str, outbox: &ScopeOutbox) -> String {
    let stats = outbox.stats();
    serde_json::json!({
        "dispatcher_id": dispatcher_id,
        "dispatched": stats.dispatched,
        "accepted": stats.accepted,
        "rejected": stats.rejected,
        "aimd_limit": outbox.limiter.current_limit(),
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outbox_scopes::OutboxScopes;
    use plexspaces_common::{RequestContext, RequestContextExt};
    use std::sync::Arc;

    fn test_outbox() -> Arc<ScopeOutbox> {
        OutboxScopes::default()
            .outbox_for(&RequestContext::new_without_auth("tenant".into(), "ns".into()))
            .unwrap()
    }

    #[test]
    fn parse_conflict_resolution_overwrite() {
        assert_eq!(
            parse_conflict_resolution("overwrite"),
            ConflictResolutionPolicy::ConflictResolutionPolicyOverwrite as i32
        );
    }

    #[test]
    fn parse_conflict_resolution_keep_original_explicit() {
        assert_eq!(
            parse_conflict_resolution("keep_original"),
            ConflictResolutionPolicy::ConflictResolutionPolicyKeepOriginal as i32
        );
    }

    #[test]
    fn parse_conflict_resolution_empty_defaults_to_keep_original() {
        assert_eq!(
            parse_conflict_resolution(""),
            ConflictResolutionPolicy::ConflictResolutionPolicyKeepOriginal as i32
        );
    }

    #[test]
    fn parse_conflict_resolution_unknown_defaults_to_keep_original() {
        assert_eq!(
            parse_conflict_resolution("unknown_value"),
            ConflictResolutionPolicy::ConflictResolutionPolicyKeepOriginal as i32
        );
    }

    #[test]
    fn outbox_status_returns_valid_json() {
        let outbox = test_outbox();
        let status = outbox_status_impl("test-dispatcher", &outbox);
        let parsed: serde_json::Value = serde_json::from_str(&status).unwrap();
        assert_eq!(parsed["dispatcher_id"], "test-dispatcher");
        assert!(parsed["dispatched"].is_number());
        assert!(parsed["accepted"].is_number());
        assert!(parsed["rejected"].is_number());
        assert!(parsed["aimd_limit"].is_number());
    }

    #[test]
    fn outbox_status_escapes_json_injection() {
        let outbox = test_outbox();
        let status = outbox_status_impl("test\"evil\\id", &outbox);
        let parsed: serde_json::Value = serde_json::from_str(&status).unwrap();
        assert_eq!(parsed["dispatcher_id"], "test\"evil\\id");
    }

    #[test]
    fn outbox_status_escapes_nested_json() {
        let outbox = test_outbox();
        let status = outbox_status_impl(r#"a","hacked":"true"#, &outbox);
        let parsed: serde_json::Value = serde_json::from_str(&status).unwrap();
        assert_eq!(parsed["dispatcher_id"], r#"a","hacked":"true"#);
        assert!(parsed.get("hacked").is_none());
    }

    #[test]
    fn outbox_counters_accumulate_per_scope() {
        let outbox = test_outbox();
        outbox.record_outcome(5, 3);
        outbox.record_outcome(1, 1);
        let status: serde_json::Value =
            serde_json::from_str(&outbox_status_impl("c", &outbox)).unwrap();
        assert_eq!(status["dispatched"], 6);
        assert_eq!(status["accepted"], 4);
        assert_eq!(status["rejected"], 2);
        assert_eq!(status["aimd_limit"], 10);
    }

    #[test]
    fn host_functions_share_one_outbox_per_scope_and_isolate_tenants() {
        let scopes = Arc::new(OutboxScopes::default());
        let host = |tenant: &str| {
            HostFunctions::new()
                .with_tenant(tenant.into(), "ns".into())
                .with_outbox_scopes(scopes.clone())
        };
        let (a1, a2, b) = (host("tenant-a"), host("tenant-a"), host("tenant-b"));
        let oa1 = a1.outbox_scope().unwrap();
        assert!(Arc::ptr_eq(&oa1, &a2.outbox_scope().unwrap()), "actors of one scope share");
        assert_eq!(oa1.limiter.scope().tenant_id, "tenant-a");

        let permit = oa1.limiter.try_acquire().unwrap();
        oa1.limiter.on_rejection(permit);
        assert_eq!(a2.outbox_scope().unwrap().limiter.current_limit(), 5);
        assert_eq!(b.outbox_scope().unwrap().limiter.current_limit(), 10, "tenant-b is unaffected");
    }

    #[test]
    fn host_functions_without_a_tenant_or_registry_have_no_outbox() {
        let no_tenant = HostFunctions::new().with_outbox_scopes(Arc::new(OutboxScopes::default()));
        assert!(no_tenant.outbox_scope().err().unwrap().contains("tenant_id"));
        let no_registry = HostFunctions::new().with_tenant("t".into(), "ns".into());
        assert!(no_registry.outbox_scope().err().unwrap().contains("registry"));
    }

    /// Sender whose `send_message` results follow a script; once the script is empty it succeeds.
    struct ScriptedSender {
        script: std::sync::Mutex<std::collections::VecDeque<Result<(), String>>>,
        calls: std::sync::atomic::AtomicU32,
    }

    impl ScriptedSender {
        fn new(script: impl IntoIterator<Item = Result<(), String>>) -> Arc<Self> {
            Arc::new(Self {
                script: std::sync::Mutex::new(script.into_iter().collect()),
                calls: Default::default(),
            })
        }

        fn calls(&self) -> u32 {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl crate::MessageSender for ScriptedSender {
        async fn send_message(&self, _: &str, _: &str, _: &str, _: &[u8]) -> Result<(), String> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.script.lock().unwrap().pop_front().unwrap_or(Ok(()))
        }

        async fn ask(&self, _: &str, _: &str, _: &str, _: Vec<u8>, _: u64) -> Result<Vec<u8>, String> {
            Ok(Vec::new())
        }

        async fn spawn_actor(
            &self,
            _: &str,
            _: &str,
            _: String,
            _: Vec<(String, String)>,
            _: Option<String>,
        ) -> Result<String, String> {
            Err("unused".to_string())
        }

        async fn stop_actor(&self, _: &str, _: &str, _: u64) -> Result<(), String> {
            Ok(())
        }

        async fn link_actor(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
            Ok(())
        }

        async fn unlink_actor(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
            Ok(())
        }

        async fn monitor_actor(&self, _: &str, _: &str) -> Result<u64, String> {
            Ok(1)
        }

        async fn demonitor_actor(&self, _: &str, _: &str, _: u64) -> Result<(), String> {
            Ok(())
        }
    }

    fn exhausted() -> Result<(), String> {
        Err(format!("{RESOURCE_EXHAUSTED}: mailbox full"))
    }

    /// Two retries at 100 ms then 200 ms, no jitter.
    fn policy() -> plexspaces_proto::common::v1::RetryPolicy {
        plexspaces_proto::common::v1::RetryPolicy {
            max_attempts: 2,
            initial_delay: Some(prost_types::Duration { seconds: 0, nanos: 100_000_000 }),
            max_delay: Some(prost_types::Duration { seconds: 10, nanos: 0 }),
            backoff_multiplier: 2.0,
            jitter_ratio: 0.0,
            ..Default::default()
        }
    }

    async fn dispatch(sender: &Arc<ScriptedSender>, outbox: &ScopeOutbox) -> serde_json::Value {
        let host = HostFunctions::with_message_sender(sender.clone());
        let result = outbox_dispatch_impl(
            &host,
            outbox,
            &policy(),
            "from",
            &["target".to_string()],
            b"payload",
            "",
            "",
            "",
        )
        .await
        .unwrap();
        serde_json::from_str(&result).expect("dispatch result is valid JSON")
    }

    #[tokio::test(start_paused = true)]
    async fn delivery_increases_the_limit_additively() {
        let (outbox, sender) = (test_outbox(), ScriptedSender::new([]));
        let result = dispatch(&sender, &outbox).await;
        assert_eq!(result, serde_json::json!({"accepted": 1, "rejected": 0, "aimd_limit": 11}));
        assert_eq!(outbox.limiter.in_flight(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn resource_exhausted_halves_the_limit_and_retries_with_backoff() {
        let (outbox, sender) = (test_outbox(), ScriptedSender::new([exhausted()]));
        let start = tokio::time::Instant::now();
        let result = dispatch(&sender, &outbox).await;
        // 10 halved to 5 by the rejection, then +1 by the delivery after the retry.
        assert_eq!(result, serde_json::json!({"accepted": 1, "rejected": 0, "aimd_limit": 6}));
        assert_eq!(sender.calls(), 2);
        assert_eq!(start.elapsed(), std::time::Duration::from_millis(100));
        assert_eq!(outbox.limiter.in_flight(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn retries_are_exhausted_after_max_attempts() {
        let (outbox, sender) = (
            test_outbox(),
            ScriptedSender::new([exhausted(), exhausted(), exhausted(), exhausted()]),
        );
        let start = tokio::time::Instant::now();
        let result = dispatch(&sender, &outbox).await;
        // First send plus two retries; each rejection halves 10 -> 5 -> 2 -> 1.
        assert_eq!(sender.calls(), 3);
        assert_eq!(result, serde_json::json!({"accepted": 0, "rejected": 1, "aimd_limit": 1}));
        assert_eq!(start.elapsed(), std::time::Duration::from_millis(300));
    }

    #[tokio::test(start_paused = true)]
    async fn permanent_errors_are_not_retried_and_leave_the_limit_alone() {
        let (outbox, sender) = (test_outbox(), ScriptedSender::new([Err("actor not found".into())]));
        let start = tokio::time::Instant::now();
        let result = dispatch(&sender, &outbox).await;
        assert_eq!(result, serde_json::json!({"accepted": 0, "rejected": 1, "aimd_limit": 10}));
        assert_eq!(sender.calls(), 1);
        assert_eq!(start.elapsed(), std::time::Duration::ZERO, "no backoff for a permanent error");
        assert_eq!(outbox.limiter.in_flight(), 0, "the permit is released");
    }

    #[tokio::test(start_paused = true)]
    async fn a_saturated_limiter_is_waited_on_and_gives_up_without_sending() {
        let (outbox, sender) = (test_outbox(), ScriptedSender::new([]));
        let held: Vec<_> = (0..outbox.limiter.current_limit())
            .map(|_| outbox.limiter.try_acquire().unwrap())
            .collect();
        let start = tokio::time::Instant::now();
        let result = dispatch(&sender, &outbox).await;
        assert_eq!(result, serde_json::json!({"accepted": 0, "rejected": 1, "aimd_limit": 10}));
        assert_eq!(sender.calls(), 0);
        assert_eq!(start.elapsed(), std::time::Duration::from_millis(300));
        drop(held);
    }

    #[tokio::test(start_paused = true)]
    async fn dispatch_updates_the_scope_status() {
        let (outbox, sender) = (test_outbox(), ScriptedSender::new([Err("boom".into())]));
        dispatch(&sender, &outbox).await;
        dispatch(&sender, &outbox).await;
        let status: serde_json::Value =
            serde_json::from_str(&outbox_status_impl("d", &outbox)).unwrap();
        assert_eq!(status["dispatched"], 2);
        assert_eq!(status["accepted"], 1);
        assert_eq!(status["rejected"], 1);
    }
}
