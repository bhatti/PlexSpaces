// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
//
// Integration tests for messaging host functions (link, unlink, monitor, demonitor)
//
// NOTE: These tests are designed to run offline without network access or SSL.
// All tests use in-memory mocks and do not require external services.

#[cfg(feature = "component-model")]
mod tests {
    use async_trait::async_trait;
    use plexspaces_actor::ActorId;
    use plexspaces_wasm_runtime::component_host::plexspaces::actor::messaging::Host;

    use plexspaces_wasm_runtime::component_host::MessagingImpl;
    use plexspaces_wasm_runtime::HostFunctions;
    use plexspaces_wasm_runtime::{GuestMessageSender, GuestSendError};
    use std::sync::Arc;

    /// Mock GuestMessageSender for testing
    struct MockMessageSender {
        link_calls: Arc<tokio::sync::Mutex<Vec<(String, String, String)>>>,
        unlink_calls: Arc<tokio::sync::Mutex<Vec<(String, String, String)>>>,
        monitor_calls: Arc<tokio::sync::Mutex<Vec<(String, String)>>>,
        monitor_refs: Arc<tokio::sync::Mutex<std::collections::HashMap<(String, String), u64>>>,
    }

    impl MockMessageSender {
        fn new() -> Self {
            Self {
                link_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
                unlink_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
                monitor_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
                monitor_refs: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            }
        }
    }

    #[async_trait]
    impl GuestMessageSender for MockMessageSender {
        async fn send_message(
            &self,
            _from: &str,
            _to: &str,
            _message_type: &str,
            _message: &[u8],
        ) -> Result<(), GuestSendError> {
            Ok(())
        }

        async fn ask(
            &self,
            _from: &str,
            _to: &str,
            _message_type: &str,
            _payload: Vec<u8>,
            _timeout_ms: u64,
        ) -> Result<Vec<u8>, GuestSendError> {
            Ok(vec![])
        }

        async fn spawn_actor(
            &self,
            _from: &str,
            _module_ref: &str,
            _role: String,
            _args: Vec<(String, String)>,
            _actor_name: Option<String>,
        ) -> Result<String, String> {
            Ok("spawned-actor".to_string())
        }

        async fn stop_actor(
            &self,
            _from: &str,
            _actor_id: &str,
            _timeout_ms: u64,
        ) -> Result<(), String> {
            Ok(())
        }

        async fn link_actor(
            &self,
            from: &str,
            actor_id: &str,
            linked_actor_id: &str,
        ) -> Result<(), String> {
            let mut calls = self.link_calls.lock().await;
            calls.push((
                from.to_string(),
                actor_id.to_string(),
                linked_actor_id.to_string(),
            ));
            Ok(())
        }

        async fn unlink_actor(
            &self,
            from: &str,
            actor_id: &str,
            linked_actor_id: &str,
        ) -> Result<(), String> {
            let mut calls = self.unlink_calls.lock().await;
            calls.push((
                from.to_string(),
                actor_id.to_string(),
                linked_actor_id.to_string(),
            ));
            Ok(())
        }

        async fn monitor_actor(&self, from: &str, actor_id: &str) -> Result<u64, String> {
            let mut calls = self.monitor_calls.lock().await;
            calls.push((from.to_string(), actor_id.to_string()));

            let monitor_ref = (calls.len() as u64) * 1000;
            let mut refs = self.monitor_refs.lock().await;
            refs.insert((from.to_string(), actor_id.to_string()), monitor_ref);

            Ok(monitor_ref)
        }

        async fn demonitor_actor(&self, _from: &str, monitor_ref: u64) -> Result<(), String> {
            // The mock holds no reference table, so every reference is unknown.
            Err(format!("Monitor reference {monitor_ref} not found"))
        }
    }

    #[tokio::test]
    async fn test_messaging_impl_link() {
        // ARRANGE
        let actor_id = ActorId::new("test-actor", "test-type", "test-ns", "test-node").unwrap();
        let actor_canonical = actor_id.to_string();
        let mock_sender = Arc::new(MockMessageSender::new());
        let host_functions = Arc::new(HostFunctions::with_message_sender(mock_sender.clone()));

        let mut messaging = MessagingImpl::new(actor_id.clone(), host_functions.clone());

        let target_canonical = "target-actor//test-type::test-ns@test-node".to_string();

        // ACT: Link two actors
        let result = messaging.link(target_canonical.clone()).await;

        // ASSERT
        assert!(result.is_ok(), "link should succeed");

        // Verify that link_actor was called
        let calls = mock_sender.link_calls.lock().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, actor_canonical);
        assert_eq!(calls[0].1, actor_canonical);
        assert_eq!(calls[0].2, target_canonical);
    }

    #[tokio::test]
    async fn test_messaging_impl_unlink() {
        // ARRANGE
        let actor_id = ActorId::new("test-actor", "test-type", "test-ns", "test-node").unwrap();
        let actor_canonical = actor_id.to_string();
        let mock_sender = Arc::new(MockMessageSender::new());
        let host_functions = Arc::new(HostFunctions::with_message_sender(mock_sender.clone()));

        let mut messaging = MessagingImpl::new(actor_id.clone(), host_functions.clone());

        let target_canonical = "target-actor//test-type::test-ns@test-node".to_string();

        // ACT: Unlink two actors
        let result = messaging.unlink(target_canonical.clone()).await;

        // ASSERT
        assert!(result.is_ok(), "unlink should succeed");

        // Verify that unlink_actor was called
        let calls = mock_sender.unlink_calls.lock().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, actor_canonical);
        assert_eq!(calls[0].1, actor_canonical);
        assert_eq!(calls[0].2, target_canonical);
    }

    #[tokio::test]
    async fn test_messaging_impl_monitor() {
        // ARRANGE
        let actor_id = ActorId::new("test-actor", "test-type", "test-ns", "test-node").unwrap();
        let mock_sender = Arc::new(MockMessageSender::new());
        let host_functions = Arc::new(HostFunctions::with_message_sender(mock_sender.clone()));

        let mut messaging = MessagingImpl::new(actor_id.clone(), host_functions.clone());

        let target_canonical = "target-actor//test-type::test-ns@test-node".to_string();

        // ACT: Monitor an actor
        let result = messaging.monitor(target_canonical.clone()).await;

        // ASSERT
        assert!(result.is_ok(), "monitor should succeed");
        let monitor_ref = result.unwrap();
        assert!(monitor_ref > 0, "monitor_ref should be non-zero");

        // Verify that monitor_actor was called
        let calls = mock_sender.monitor_calls.lock().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "test-actor//test-type::test-ns@test-node");
        assert_eq!(calls[0].1, target_canonical);
    }

    #[tokio::test]
    async fn test_messaging_impl_demonitor_not_implemented() {
        // ARRANGE
        let actor_id = ActorId::new("test-actor", "test-type", "test-ns", "test-node").unwrap();
        let mock_sender = Arc::new(MockMessageSender::new());
        let host_functions = Arc::new(HostFunctions::with_message_sender(mock_sender.clone()));

        let mut messaging = MessagingImpl::new(actor_id.clone(), host_functions.clone());

        // ACT: Demonitor with non-existent monitor_ref (should return ActorNotFound error)
        let result = messaging.demonitor(12345).await;

        // ASSERT
        assert_eq!(
            result.as_ref().unwrap_err(),
            concat!(
                r#"{"code":"internal","message":"Failed to demonitor actor: "#,
                r#"Monitor reference 12345 not found"}"#
            )
        );
        let error = result.unwrap_err();
        // actor-error is now a string (JSON), not a record
        assert!(
            error.contains("actor-not-found") || error.contains("not found"),
            "Error should indicate actor not found, got: {}",
            error
        );
    }

    #[tokio::test]
    async fn test_messaging_impl_link_no_message_sender() {
        // ARRANGE
        let actor_id = ActorId::new("test-actor", "test-type", "test-ns", "test-node").unwrap();
        let host_functions = Arc::new(HostFunctions::new()); // No message sender

        let mut messaging = MessagingImpl::new(actor_id.clone(), host_functions.clone());

        // ACT: Try to link (should fail)
        let result = messaging.link("target-actor".to_string()).await;

        // ASSERT
        assert_eq!(
            result.as_ref().unwrap_err(),
            concat!(
                r#"{"code":"internal","message":"Failed to link actor: "#,
                r#"Message sender not configured for link_actor"}"#
            )
        );
        let error = result.unwrap_err();
        // actor-error is now a string (JSON), not a record
        assert!(
            error.contains("internal") || error.contains("Internal"),
            "Error should indicate internal error, got: {}",
            error
        );
        assert!(
            error.contains("not configured"),
            "Error should mention not configured, got: {}",
            error
        );
    }

    /// Records the `from` of every `send_message`.
    #[derive(Default)]
    struct SenderLog {
        from: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait]
    impl GuestMessageSender for SenderLog {
        async fn send_message(
            &self,
            from: &str,
            _: &str,
            _: &str,
            _: &[u8],
        ) -> Result<(), GuestSendError> {
            self.from.lock().unwrap().push(from.to_string());
            Ok(())
        }
        async fn ask(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: Vec<u8>,
            _: u64,
        ) -> Result<Vec<u8>, GuestSendError> {
            Ok(vec![])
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
            Err("unused".to_string())
        }
        async fn link_actor(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
            Err("unused".to_string())
        }
        async fn unlink_actor(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
            Err("unused".to_string())
        }
        async fn monitor_actor(&self, _: &str, _: &str) -> Result<u64, String> {
            Err("unused".to_string())
        }
        async fn demonitor_actor(&self, _: &str, _: u64) -> Result<(), String> {
            Err("unused".to_string())
        }
    }

    #[tokio::test]
    async fn forward_is_always_sent_as_this_actor_not_the_named_original_sender() {
        let log = Arc::new(SenderLog::default());
        let host_functions = Arc::new(HostFunctions::with_message_sender(
            log.clone() as Arc<dyn GuestMessageSender>
        ));
        let actor_id = ActorId::new("fwd", "test-type", "test-ns", "test-node").unwrap();
        let mut messaging = MessagingImpl::new(actor_id.clone(), host_functions);

        messaging
            .forward(
                "target".to_string(),
                "msg".to_string(),
                vec![1],
                "victim//other::tenant-b-ns@node-b".to_string(),
                None,
            )
            .await
            .unwrap();
        messaging
            .tell("target".to_string(), "msg".to_string(), vec![1])
            .await
            .unwrap();

        let from = log.from.lock().unwrap();
        assert_eq!(*from, vec![actor_id.to_string(), actor_id.to_string()]);
    }

    #[tokio::test(start_paused = true)]
    async fn send_after_ids_never_collide_and_are_cancellable() {
        let actor_id = ActorId::new("t", "test-type", "test-ns", "test-node").unwrap();
        let mut messaging = MessagingImpl::new(actor_id, Arc::new(HostFunctions::new()));

        let mut ids = std::collections::HashSet::new();
        for _ in 0..50 {
            let id = messaging
                .send_after(1_000, "tick".to_string(), vec![])
                .await
                .unwrap();
            assert!(ids.insert(id), "timer id {id} was issued twice");
        }
        for id in ids {
            assert!(messaging.cancel_timer(id).await.is_ok());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_timer_that_already_fired_leaves_nothing_to_cancel() {
        let actor_id = ActorId::new("t", "test-type", "test-ns", "test-node").unwrap();
        let mut messaging = MessagingImpl::new(actor_id, Arc::new(HostFunctions::new()));

        let id = messaging
            .send_after(0, "tick".to_string(), vec![])
            .await
            .unwrap();
        // The current-thread runtime runs the fired timer's task to completion while this
        // test yields; no wall clock is involved.
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }

        let error = messaging.cancel_timer(id).await.unwrap_err();
        assert!(
            error.contains("not found") || error.contains("not-found"),
            "{error}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn send_after_refuses_an_excessive_delay_and_too_many_pending_timers() {
        use plexspaces_wasm_runtime::host_functions::{
            MAX_PENDING_TIMERS_PER_ACTOR, MAX_TIMER_DELAY_MS,
        };
        let actor_id = ActorId::new("t", "test-type", "test-ns", "test-node").unwrap();
        let mut messaging = MessagingImpl::new(actor_id, Arc::new(HostFunctions::new()));

        let error = messaging
            .send_after(MAX_TIMER_DELAY_MS + 1, "tick".to_string(), vec![])
            .await
            .unwrap_err();
        assert!(
            error.contains("invalid-input") && error.contains("exceeds the maximum"),
            "{error}"
        );

        for _ in 0..MAX_PENDING_TIMERS_PER_ACTOR {
            messaging
                .send_after(MAX_TIMER_DELAY_MS, "tick".to_string(), vec![])
                .await
                .unwrap();
        }
        let error = messaging
            .send_after(1, "tick".to_string(), vec![])
            .await
            .unwrap_err();
        assert!(error.contains("resource-exhausted"), "{error}");
    }

    #[tokio::test(start_paused = true)]
    async fn guest_sleep_is_clamped_to_the_maximum() {
        use plexspaces_wasm_runtime::host_functions::MAX_GUEST_SLEEP_MS;
        let actor_id = ActorId::new("t", "test-type", "test-ns", "test-node").unwrap();
        let mut messaging = MessagingImpl::new(actor_id, Arc::new(HostFunctions::new()));

        let start = tokio::time::Instant::now();
        messaging.sleep(u64::MAX).await;

        assert_eq!(
            start.elapsed(),
            std::time::Duration::from_millis(MAX_GUEST_SLEEP_MS)
        );
    }
}
