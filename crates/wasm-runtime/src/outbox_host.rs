// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Shared outbox host logic for WASM actors.
//! Uses the core ConcurrencyLimiter (AIMD) from `plexspaces_channel::outbox` and compute_backoff
//! from plexspaces-common — the same flow control that embedded Rust actors get. Limiter, stats
//! and metrics live in the actor's [`ScopeOutbox`], shared by all actors of its tenant/namespace.

use crate::host_functions::HostFunctions;
use crate::outbox_scopes::ScopeOutbox;
use plexspaces_common::retry::compute_backoff;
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
    let mut queued: u64 = 0;

    for target_id in target_actor_ids {
        let outcome = dispatch_single(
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
        match outcome {
            Dispatched::Delivered => accepted += 1,
            Dispatched::Queued => queued += 1,
            Dispatched::Rejected => {}
        }
    }

    let rejected = total - accepted - queued;
    outbox.record_outcome(total, accepted, queued);

    Ok(serde_json::json!({
        "accepted": accepted,
        "queued": queued,
        "rejected": rejected,
        "aimd_limit": outbox.limiter.current_limit(),
    })
    .to_string())
}

/// How one message of a dispatch ended.
enum Dispatched {
    /// Handed to the target.
    Delivered,
    /// Stored in the node outbox; the relay delivers it.
    Queued,
    /// Neither delivered nor stored: lost to the sender (the outbox is unavailable or refused).
    Rejected,
}

/// The fast path is the AIMD-paced direct tell. When it gives up (limiter saturated, target at
/// capacity after the retries, or any other delivery failure) the message goes to the node
/// outbox, as `tell_reliable` does, so the guest's message survives a down destination.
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
) -> Dispatched {
    let max_retries = if retry_policy.max_attempts > 0 {
        retry_policy.max_attempts
    } else {
        DEFAULT_MAX_RETRIES
    };
    let queue = || async {
        match host_functions
            .send_message_durable(
                actor_id,
                target_id,
                msg_type,
                payload,
                idempotency_key,
                conflict_resolution_i32,
            )
            .await
        {
            Ok(()) => Dispatched::Queued,
            Err(e) => {
                tracing::warn!(target_id = %target_id, error = %e, "outbox_dispatch: not persisted");
                Dispatched::Rejected
            }
        }
    };

    for attempt in 0..=max_retries {
        let Some(permit) = outbox.limiter.try_acquire() else {
            // At AIMD capacity: wait for in-flight sends to finish, then try again.
            if attempt == max_retries {
                return queue().await;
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
                return Dispatched::Delivered;
            }
            Err(e) if e.kind == crate::host_functions::SendErrorKind::ResourceExhausted => {
                outbox.limiter.on_rejection(permit);
                outbox.record_backpressure();
                if attempt == max_retries {
                    return queue().await;
                }
                tokio::time::sleep(retry_backoff(retry_policy, attempt)).await;
            }
            Err(e) => {
                // Not a congestion signal: release the permit without touching the limit.
                drop(permit);
                tracing::warn!(
                    target_id = %target_id,
                    error = %e,
                    "outbox_dispatch: delivery failed, handing the message to the outbox"
                );
                return queue().await;
            }
        }
    }
    queue().await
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
        "queued": stats.queued,
        "rejected": stats.rejected,
        "aimd_limit": outbox.limiter.current_limit(),
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_functions::{GuestSendError, SendErrorKind};
    use crate::outbox_scopes::OutboxScopes;
    use plexspaces_common::{RequestContext, RequestContextExt};
    use std::sync::Arc;

    fn test_outbox() -> Arc<ScopeOutbox> {
        OutboxScopes::default()
            .outbox_for(&RequestContext::new_without_auth(
                "tenant".into(),
                "ns".into(),
            ))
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
        outbox.record_outcome(5, 3, 0);
        outbox.record_outcome(1, 1, 0);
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
        assert!(
            Arc::ptr_eq(&oa1, &a2.outbox_scope().unwrap()),
            "actors of one scope share"
        );
        assert_eq!(oa1.limiter.scope().tenant_id, "tenant-a");

        let permit = oa1.limiter.try_acquire().unwrap();
        oa1.limiter.on_rejection(permit);
        assert_eq!(a2.outbox_scope().unwrap().limiter.current_limit(), 5);
        assert_eq!(
            b.outbox_scope().unwrap().limiter.current_limit(),
            10,
            "tenant-b is unaffected"
        );
    }

    #[test]
    fn an_actor_keeps_its_scope_and_learned_limit_after_every_other_holder_is_gone() {
        let scopes = Arc::new(OutboxScopes::default());
        let host = HostFunctions::new()
            .with_tenant("tenant-a".into(), "ns".into())
            .with_outbox_scopes(scopes.clone());
        let first = host.outbox_scope().unwrap();
        let permit = first.limiter.try_acquire().unwrap();
        first.limiter.on_rejection(permit);
        drop(first);

        let crowd: Vec<_> = (0..3000)
            .map(|i| {
                scopes
                    .outbox_for(&RequestContext::new_without_auth("other".into(), format!("ns-{i}")))
                    .unwrap()
            })
            .collect();
        drop(crowd);

        assert_eq!(host.outbox_scope().unwrap().limiter.current_limit(), 5);
        let fresh = HostFunctions::new()
            .with_tenant("tenant-a".into(), "ns".into())
            .with_outbox_scopes(scopes);
        assert_eq!(
            fresh.outbox_scope().unwrap().limiter.current_limit(),
            5,
            "a later actor of the scope joins the learned state"
        );
    }

    #[test]
    fn host_functions_without_a_tenant_or_registry_have_no_outbox() {
        let no_tenant = HostFunctions::new().with_outbox_scopes(Arc::new(OutboxScopes::default()));
        assert!(no_tenant
            .outbox_scope()
            .err()
            .unwrap()
            .contains("tenant_id"));
        let no_registry = HostFunctions::new().with_tenant("t".into(), "ns".into());
        assert!(no_registry
            .outbox_scope()
            .err()
            .unwrap()
            .contains("registry"));
    }

    /// Sender whose `send_message` results follow a script; once the script is empty it succeeds.
    struct ScriptedSender {
        script: std::sync::Mutex<std::collections::VecDeque<Result<(), GuestSendError>>>,
        calls: std::sync::atomic::AtomicU32,
        /// Targets stored by `send_message_durable`; `None` = the node has no outbox.
        stored: std::sync::Mutex<Option<Vec<String>>>,
    }

    impl ScriptedSender {
        fn new(script: impl IntoIterator<Item = Result<(), GuestSendError>>) -> Arc<Self> {
            Arc::new(Self {
                script: std::sync::Mutex::new(script.into_iter().collect()),
                calls: Default::default(),
                stored: Default::default(),
            })
        }

        /// A sender whose node runs an outbox.
        fn with_outbox(self: Arc<Self>) -> Arc<Self> {
            *self.stored.lock().unwrap() = Some(Vec::new());
            self
        }

        fn stored(&self) -> Option<Vec<String>> {
            self.stored.lock().unwrap().clone()
        }

        fn calls(&self) -> u32 {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl crate::GuestMessageSender for ScriptedSender {
        async fn send_message(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &[u8],
        ) -> Result<(), GuestSendError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.script.lock().unwrap().pop_front().unwrap_or(Ok(()))
        }

        async fn send_message_durable(
            &self,
            _: &str,
            to: &str,
            _: &str,
            _: &[u8],
            _: &str,
            _: i32,
        ) -> Result<(), String> {
            match self.stored.lock().unwrap().as_mut() {
                Some(stored) => {
                    stored.push(to.to_string());
                    Ok(())
                }
                None => Err(crate::host_functions::OUTBOX_UNAVAILABLE.to_string()),
            }
        }

        async fn ask(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: Vec<u8>,
            _: u64,
        ) -> Result<Vec<u8>, GuestSendError> {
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

        async fn demonitor_actor(&self, _: &str, _: u64) -> Result<(), String> {
            Ok(())
        }
    }

    fn exhausted() -> Result<(), GuestSendError> {
        Err(GuestSendError::new(
            SendErrorKind::ResourceExhausted,
            "mailbox full",
        ))
    }

    /// Two retries at 100 ms then 200 ms, no jitter.
    fn policy() -> plexspaces_proto::common::v1::RetryPolicy {
        plexspaces_proto::common::v1::RetryPolicy {
            max_attempts: 2,
            initial_delay: Some(prost_types::Duration {
                seconds: 0,
                nanos: 100_000_000,
            }),
            max_delay: Some(prost_types::Duration {
                seconds: 10,
                nanos: 0,
            }),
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
        assert_eq!(
            result,
            serde_json::json!({"accepted": 1, "queued": 0, "rejected": 0, "aimd_limit": 11})
        );
        assert_eq!(outbox.limiter.in_flight(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn resource_exhausted_halves_the_limit_and_retries_with_backoff() {
        let (outbox, sender) = (test_outbox(), ScriptedSender::new([exhausted()]));
        let start = tokio::time::Instant::now();
        let result = dispatch(&sender, &outbox).await;
        // 10 halved to 5 by the rejection, then +1 by the delivery after the retry.
        assert_eq!(
            result,
            serde_json::json!({"accepted": 1, "queued": 0, "rejected": 0, "aimd_limit": 6})
        );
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
        assert_eq!(
            result,
            serde_json::json!({"accepted": 0, "queued": 0, "rejected": 1, "aimd_limit": 1})
        );
        assert_eq!(start.elapsed(), std::time::Duration::from_millis(300));
    }

    #[tokio::test(start_paused = true)]
    async fn permanent_errors_are_not_retried_and_leave_the_limit_alone() {
        let (outbox, sender) = (
            test_outbox(),
            ScriptedSender::new([Err("actor not found".into())]),
        );
        let start = tokio::time::Instant::now();
        let result = dispatch(&sender, &outbox).await;
        assert_eq!(
            result,
            serde_json::json!({"accepted": 0, "queued": 0, "rejected": 1, "aimd_limit": 10})
        );
        assert_eq!(sender.calls(), 1);
        assert_eq!(
            start.elapsed(),
            std::time::Duration::ZERO,
            "no backoff for a permanent error"
        );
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
        assert_eq!(
            result,
            serde_json::json!({"accepted": 0, "queued": 0, "rejected": 1, "aimd_limit": 10})
        );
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

    #[tokio::test(start_paused = true)]
    async fn a_dispatch_that_gives_up_is_stored_in_the_node_outbox() {
        let (outbox, sender) = (
            test_outbox(),
            ScriptedSender::new([exhausted(), exhausted(), exhausted()]).with_outbox(),
        );
        let result = dispatch(&sender, &outbox).await;
        assert_eq!(result["queued"], 1);
        assert_eq!(
            (result["accepted"].clone(), result["rejected"].clone()),
            (0.into(), 0.into())
        );
        assert_eq!(sender.stored(), Some(vec!["target".to_string()]));
        assert_eq!(outbox.stats().queued, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_permanent_failure_is_stored_in_the_node_outbox() {
        let (outbox, sender) = (
            test_outbox(),
            ScriptedSender::new([Err("destination down".into())]).with_outbox(),
        );
        let result = dispatch(&sender, &outbox).await;
        assert_eq!(result["queued"], 1);
        assert_eq!(sender.calls(), 1, "not retried in process");
        assert_eq!(outbox.limiter.current_limit(), 10, "no congestion signal");
    }

    #[tokio::test(start_paused = true)]
    async fn without_an_outbox_a_give_up_is_rejected_not_persisted() {
        let (outbox, sender) = (
            test_outbox(),
            ScriptedSender::new([Err("destination down".into())]),
        );
        let result = dispatch(&sender, &outbox).await;
        assert_eq!(result["queued"], 0);
        assert_eq!(result["rejected"], 1);
        assert_eq!(sender.stored(), None);
        assert_eq!(outbox.stats().queued, 0);
    }
}
