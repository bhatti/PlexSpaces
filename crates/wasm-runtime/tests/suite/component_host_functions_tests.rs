// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Unit tests for component host function implementations
//! Tests the host function bindings for WASM components

#[cfg(feature = "component-model")]
mod tests {
    use plexspaces_actor::ActorId;
    use plexspaces_wasm_runtime::component_host::plexspaces::actor::{
        channels::Host as ChannelsHost,
        durability::Host as DurabilityHost,
        logging::Host as LoggingHost,
        messaging::Host as MessagingHost,
        tuplespace::Host as TuplespaceHost,
        types::{Context, SpawnOptions},
    };
    use plexspaces_wasm_runtime::component_host::{
        ChannelsImpl, DurabilityImpl, LoggingImpl, MessagingImpl, TuplespaceImpl,
    };
    use plexspaces_wasm_runtime::HostFunctions;
    use std::sync::Arc;

    // Helper to create context for tests
    fn test_context(tenant_id: &str, namespace: &str) -> Context {
        Context {
            tenant_id: tenant_id.to_string(),
            namespace: namespace.to_string(),
            headers: vec![],
        }
    }

    fn create_test_host_functions() -> Arc<HostFunctions> {
        Arc::new(HostFunctions::new())
    }

    #[tokio::test]
    async fn test_logging_impl() {
        // ARRANGE
        let actor_id = ActorId::new("test-actor", "test-type", "test-ns", "test-node").unwrap();
        let mut logging = LoggingImpl {
            actor_id: actor_id.clone(),
        };

        // ACT & ASSERT: All logging functions should not panic
        logging.trace("test trace message".to_string()).await;
        logging.debug("test debug message".to_string()).await;
        logging.info("test info message".to_string()).await;
        logging.warn("test warn message".to_string()).await;
        logging.error("test error message".to_string()).await;

        // Note: LogLevel and other generated types are not easily accessible in tests
        // These tests verify the implementations don't panic

        // Test span functions
        let span_id = logging.start_span("test-span".to_string()).await;
        logging.end_span(span_id).await;
        logging
            .add_span_event("test-event".to_string(), vec![])
            .await;
    }

    #[tokio::test]
    async fn test_messaging_impl_tell() {
        // ARRANGE
        let actor_id = ActorId::new("test-actor", "test-type", "test-ns", "test-node").unwrap();
        let host_functions = create_test_host_functions();
        let mut messaging = MessagingImpl::new(actor_id.clone(), host_functions.clone());

        // ACT: Test tell (should work even without message sender configured)
        let result = messaging
            .tell(
                "target-actor".to_string(),
                "test-msg".to_string(),
                vec![1, 2, 3],
            )
            .await;

        // ASSERT: Should succeed (even if message sender not configured, it logs and returns success)
        assert!(result.is_ok(), "tell should succeed");
        let message_id = result.unwrap();
        assert!(!message_id.is_empty(), "message_id should not be empty");
    }

    #[tokio::test]
    async fn test_messaging_impl_self_id() {
        // ARRANGE
        let actor_id = ActorId::new("test-actor", "test-type", "test-ns", "test-node").unwrap();
        let host_functions = create_test_host_functions();
        let mut messaging = MessagingImpl::new(actor_id.clone(), host_functions);

        // ACT
        let self_id = messaging.self_id().await;

        // ASSERT
        assert_eq!(self_id, actor_id.to_string());
    }

    #[tokio::test]
    async fn test_messaging_impl_now() {
        // ARRANGE
        let actor_id = ActorId::new("test-actor", "test-type", "test-ns", "test-node").unwrap();
        let host_functions = create_test_host_functions();
        let mut messaging = MessagingImpl::new(actor_id, host_functions);

        // ACT
        let timestamp1 = messaging.now().await;
        // The host reads the wall clock in milliseconds: yield until it ticks over.
        let mut timestamp2 = messaging.now().await;
        while timestamp2 <= timestamp1 {
            tokio::task::yield_now().await;
            timestamp2 = messaging.now().await;
        }

        // ASSERT
        assert!(timestamp2 > timestamp1, "timestamp should increase");
        assert!(timestamp1 > 0, "timestamp should be positive");
    }

    #[tokio::test(start_paused = true)]
    async fn test_messaging_impl_sleep() {
        // ARRANGE
        let actor_id = ActorId::new("test-actor", "test-type", "test-ns", "test-node").unwrap();
        let host_functions = create_test_host_functions();
        let mut messaging = MessagingImpl::new(actor_id, host_functions);

        // ACT: Sleep for 50ms on the paused clock
        let start = tokio::time::Instant::now();
        messaging.sleep(50).await;
        let duration = start.elapsed();

        // ASSERT: The paused clock advances exactly to the sleep deadline
        assert_eq!(duration, std::time::Duration::from_millis(50));
    }

    #[tokio::test]
    async fn test_messaging_impl_ask_without_sender() {
        // ARRANGE: Test ask without message sender configured
        let actor_id = ActorId::new("test-actor", "test-type", "test-ns", "test-node").unwrap();
        let host_functions = create_test_host_functions();
        let mut messaging = MessagingImpl::new(actor_id, host_functions);

        // ACT & ASSERT: ask should return error when message sender not configured
        let ask_result = messaging
            .ask("target".to_string(), "msg".to_string(), vec![], 1000)
            .await;
        // actor-error is a JSON string: the code and the host's fixed message
        assert_eq!(
            ask_result.unwrap_err(),
            r#"{"code":"internal","message":"Message sender not configured for ask"}"#
        );
    }

    #[tokio::test]
    async fn test_messaging_impl_ask_with_mock_sender() {
        // ARRANGE: Create mock message sender that handles ask/reply
        use plexspaces_wasm_runtime::{GuestMessageSender, GuestSendError, SendErrorKind};
        use std::collections::HashMap;
        use std::sync::Arc;
        use tokio::sync::RwLock;

        struct MockMessageSender {
            replies: Arc<RwLock<HashMap<String, Vec<u8>>>>,
        }

        #[async_trait::async_trait]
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
                to: &str,
                message_type: &str,
                payload: Vec<u8>,
                timeout_ms: u64,
            ) -> Result<Vec<u8>, GuestSendError> {
                // Simulate reply: echo back payload with prefix
                if timeout_ms == 0 {
                    return Err(GuestSendError::new(SendErrorKind::Timeout, "Timeout"));
                }
                let reply_key = format!("{}:{}", to, message_type);
                let mut replies = self.replies.write().await;
                if let Some(reply) = replies.remove(&reply_key) {
                    Ok(reply)
                } else {
                    // Default reply: echo payload
                    Ok(format!("reply:{}", String::from_utf8_lossy(&payload)).into_bytes())
                }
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
                _from: &str,
                _actor_id: &str,
                _linked_actor_id: &str,
            ) -> Result<(), String> {
                Ok(())
            }

            async fn unlink_actor(
                &self,
                _from: &str,
                _actor_id: &str,
                _linked_actor_id: &str,
            ) -> Result<(), String> {
                Ok(())
            }

            async fn monitor_actor(&self, _from: &str, _actor_id: &str) -> Result<u64, String> {
                Ok(1)
            }

            async fn demonitor_actor(&self, _from: &str, _monitor_ref: u64) -> Result<(), String> {
                Ok(())
            }
        }

        let mock_sender = MockMessageSender {
            replies: Arc::new(RwLock::new(HashMap::new())),
        };
        let host_functions = Arc::new(plexspaces_wasm_runtime::HostFunctions::with_message_sender(
            Arc::new(mock_sender),
        ));
        let actor_id = ActorId::new("test-actor", "test-type", "test-ns", "test-node").unwrap();
        let mut messaging = MessagingImpl::new(actor_id, host_functions);

        // ACT: Test ask with mock sender
        let ask_result = messaging
            .ask(
                "target-actor".to_string(),
                "get".to_string(),
                b"request-data".to_vec(),
                5000,
            )
            .await;

        // ASSERT: Should succeed and return reply
        assert!(ask_result.is_ok(), "ask should succeed with mock sender");
        let reply = ask_result.unwrap();
        let reply_str = String::from_utf8_lossy(&reply);
        assert!(reply_str.contains("reply:"), "reply should contain prefix");
        assert!(
            reply_str.contains("request-data"),
            "reply should echo request"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_messaging_impl_ask_timeout() {
        // ARRANGE: Create mock sender that simulates timeout
        use plexspaces_wasm_runtime::{GuestMessageSender, GuestSendError, SendErrorKind};

        struct TimeoutMessageSender;

        #[async_trait::async_trait]
        impl GuestMessageSender for TimeoutMessageSender {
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
                timeout_ms: u64,
            ) -> Result<Vec<u8>, GuestSendError> {
                if timeout_ms < 100 {
                    tokio::time::sleep(tokio::time::Duration::from_millis(timeout_ms + 10)).await;
                    Err(GuestSendError::new(SendErrorKind::Timeout, "Timeout"))
                } else {
                    Ok(b"reply".to_vec())
                }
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
                _from: &str,
                _actor_id: &str,
                _linked_actor_id: &str,
            ) -> Result<(), String> {
                Ok(())
            }

            async fn unlink_actor(
                &self,
                _from: &str,
                _actor_id: &str,
                _linked_actor_id: &str,
            ) -> Result<(), String> {
                Ok(())
            }

            async fn monitor_actor(&self, _from: &str, _actor_id: &str) -> Result<u64, String> {
                Ok(1)
            }

            async fn demonitor_actor(&self, _from: &str, _monitor_ref: u64) -> Result<(), String> {
                Ok(())
            }
        }

        let host_functions = Arc::new(plexspaces_wasm_runtime::HostFunctions::with_message_sender(
            Arc::new(TimeoutMessageSender),
        ));
        let actor_id = ActorId::new("test-actor", "test-type", "test-ns", "test-node").unwrap();
        let mut messaging = MessagingImpl::new(actor_id, host_functions);

        // ACT: Test ask with short timeout
        let ask_result = messaging
            .ask(
                "target".to_string(),
                "msg".to_string(),
                vec![],
                50, // Short timeout
            )
            .await;

        // ASSERT: Should timeout
        let error = ask_result.expect_err("ask should timeout");
        assert!(error.starts_with(r#"{"code":"timeout""#), "{error}");
    }

    #[tokio::test]
    async fn test_tuplespace_impl_placeholders() {
        // ARRANGE
        let actor_id = ActorId::new("test-actor", "test-type", "test-ns", "test-node").unwrap();
        let mut tuplespace = TuplespaceImpl::new(None, actor_id);

        // ACT & ASSERT: Without a tuplespace provider, operations return errors
        const NO_PROVIDER: &str =
            r#"{"code":"not-implemented","message":"TupleSpaceProvider not available"}"#;
        let write_result = tuplespace.write(test_context("", ""), vec![]).await;
        assert_eq!(write_result.err().as_deref(), Some(NO_PROVIDER));

        let read_result = tuplespace.read(test_context("", ""), vec![]).await;
        assert_eq!(read_result.err().as_deref(), Some(NO_PROVIDER));

        let count_result = tuplespace.count(test_context("", ""), vec![]).await;
        assert_eq!(count_result.err().as_deref(), Some(NO_PROVIDER));
    }

    /// A channel service whose every call fails with one code.
    struct FailingChannels(plexspaces_proto::channel::v1::ChannelErrorCode);

    impl FailingChannels {
        fn error(&self) -> plexspaces_common::channel_service::ChannelServiceError {
            plexspaces_common::channel_service::ChannelServiceError::new(self.0.clone(), "failed")
        }
    }

    #[async_trait::async_trait]
    impl plexspaces_common::channel_service::ChannelService for FailingChannels {
        async fn send_to_queue(
            &self,
            _: &plexspaces_actor::RequestContext,
            _: &str,
            _: plexspaces_proto::common::v1::Message,
        ) -> Result<String, plexspaces_common::channel_service::ChannelServiceError> {
            Err(self.error())
        }
        async fn publish_to_topic(
            &self,
            _: &plexspaces_actor::RequestContext,
            _: &str,
            _: plexspaces_proto::common::v1::Message,
        ) -> Result<String, plexspaces_common::channel_service::ChannelServiceError> {
            Err(self.error())
        }
        async fn subscribe_to_topic(
            &self,
            _: &plexspaces_actor::RequestContext,
            _: &str,
        ) -> Result<
            plexspaces_common::channel_service::MessageStream,
            plexspaces_common::channel_service::ChannelServiceError,
        > {
            Err(self.error())
        }
        async fn receive_from_queue(
            &self,
            _: &plexspaces_actor::RequestContext,
            _: &str,
            _: Option<std::time::Duration>,
        ) -> Result<
            Option<plexspaces_proto::common::v1::Message>,
            plexspaces_common::channel_service::ChannelServiceError,
        > {
            Err(self.error())
        }
        async fn shutdown(&self) {}
    }

    /// The guest-visible error code of a failed call (`{"code":"...","message":"..."}`).
    fn guest_code(error: &str) -> String {
        serde_json::from_str::<serde_json::Value>(error).unwrap()["code"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[tokio::test]
    async fn a_failed_channel_call_reaches_the_guest_with_a_typed_code() {
        use plexspaces_proto::channel::v1::ChannelErrorCode as Code;
        for (code, expected) in [
            (Code::ChannelErrorFull, "resource-exhausted"),
            (Code::ChannelErrorTimeout, "timeout"),
            (Code::ChannelErrorPayloadTooLarge, "invalid-message"),
            (Code::ChannelErrorInvalidConfiguration, "invalid-message"),
            (Code::ChannelErrorClosed, "delivery-failed"),
            (Code::ChannelErrorNotSupported, "not-supported"),
            (Code::ChannelErrorInternal, "internal"),
            (Code::ChannelErrorNotFound, "internal"),
        ] {
            let host = Arc::new(HostFunctions::with_channel_service(Arc::new(
                FailingChannels(code.clone()),
            )));
            let mut channels = ChannelsImpl::new(test_actor_id(), host);
            let send = channels
                .channel_send(String::new(), "q".into(), "t".into(), vec![1])
                .await
                .unwrap_err();
            let receive = channels
                .channel_receive(String::new(), "q".into(), 0)
                .await
                .unwrap_err();
            let publish = channels
                .channel_publish(String::new(), "topic".into(), "t".into(), vec![1])
                .await
                .unwrap_err();
            for (call, error) in [("send", send), ("receive", receive), ("publish", publish)] {
                assert_eq!(guest_code(&error), expected, "{call} with {code:?}");
            }
        }
    }

    #[tokio::test]
    async fn test_channels_impl_send_to_queue() {
        // ARRANGE
        let host_functions = create_test_host_functions();
        let channels = ChannelsImpl::new(test_actor_id(), host_functions);

        // ACT: Test send_to_queue
        let result = channels
            .host_functions
            .send_to_queue("test-queue", "test-msg", vec![1, 2, 3])
            .await;

        // ASSERT: Should fail without channel service configured
        assert_eq!(
            result.err().map(|e| e.message).as_deref(),
            Some("Channel service not configured")
        );
    }

    #[tokio::test]
    async fn test_channels_impl_receive_from_queue() {
        // ARRANGE
        let host_functions = create_test_host_functions();
        let channels = ChannelsImpl::new(test_actor_id(), host_functions);

        // ACT: Test receive_from_queue (with timeout 0 = poll immediately)
        let result = channels
            .host_functions
            .receive_from_queue("test-queue", 0)
            .await;

        // ASSERT: Should fail without channel service configured
        assert_eq!(
            result.err().map(|e| e.message).as_deref(),
            Some("Channel service not configured")
        );
    }

    #[tokio::test]
    async fn test_channels_impl_publish_to_topic() {
        // ARRANGE
        let host_functions = create_test_host_functions();
        let channels = ChannelsImpl::new(test_actor_id(), host_functions);

        // ACT: Test publish_to_topic
        let result = channels
            .host_functions
            .publish_to_topic("test-topic", "test-msg", vec![1, 2, 3])
            .await;

        // ASSERT: Should fail without channel service configured
        assert_eq!(
            result.err().map(|e| e.message).as_deref(),
            Some("Channel service not configured")
        );
    }

    fn test_actor_id() -> ActorId {
        ActorId::new("test-actor", "test-type", "test-ns", "test-node").unwrap()
    }

    /// `ChannelsImpl` on a real channel service, deployed for tenant `tenant-1` / `ns-1`.
    fn channels_on_real_service() -> ChannelsImpl {
        let service = Arc::new(plexspaces_channel::ChannelServiceImpl::new());
        let host_functions = HostFunctions::with_channel_service(service)
            .with_tenant("tenant-1".to_string(), "ns-1".to_string());
        ChannelsImpl::new(test_actor_id(), Arc::new(host_functions))
    }

    #[tokio::test]
    async fn test_channels_impl_send_then_receive_with_poll_and_timeout() {
        let mut channels = channels_on_real_service();

        // timeout-ms = 0 polls: an empty queue answers immediately.
        assert!(channels
            .channel_receive(String::new(), "jobs".to_string(), 0)
            .await
            .unwrap()
            .is_none());

        channels
            .channel_send(
                String::new(),
                "jobs".to_string(),
                "job".to_string(),
                b"payload".to_vec(),
            )
            .await
            .unwrap();
        let message = channels
            .channel_receive(String::new(), "jobs".to_string(), 0)
            .await
            .unwrap()
            .expect("message");
        assert_eq!(
            (message.msg_type.as_str(), message.payload.as_slice()),
            ("job", &b"payload"[..])
        );
        // Consumed: a second receive finds nothing.
        assert!(channels
            .channel_receive(String::new(), "jobs".to_string(), 0)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn test_channels_impl_ack_nack_are_refused_and_subscribe_needs_a_sender() {
        let mut channels = channels_on_real_service();
        channels
            .channel_send(
                String::new(),
                "jobs".to_string(),
                "job".to_string(),
                vec![1],
            )
            .await
            .unwrap();
        let message = channels
            .channel_receive(String::new(), "jobs".to_string(), 0)
            .await
            .unwrap()
            .expect("message");

        let ack = channels
            .channel_ack(String::new(), "jobs".to_string(), message.id.clone())
            .await
            .unwrap_err();
        assert!(ack.contains("not-supported"), "{ack}");
        let nack = channels
            .channel_nack(String::new(), "jobs".to_string(), message.id, true)
            .await
            .unwrap_err();
        assert!(nack.contains("not-supported"), "{nack}");
        let subscribe = channels
            .channel_subscribe(String::new(), "events".to_string(), String::new())
            .await
            .unwrap_err();
        assert!(subscribe.contains("not-supported"), "{subscribe}");
        // Delivery goes through the node's message sender, which this host has none of.
        let unsubscribe = channels
            .channel_unsubscribe("any".to_string())
            .await
            .unwrap_err();
        assert!(unsubscribe.contains("not-found"), "{unsubscribe}");
    }

    #[tokio::test]
    async fn test_durability_impl_placeholders() {
        // ARRANGE
        let host_functions = Arc::new(HostFunctions::new());
        let actor_id = ActorId::new("test-actor", "test-type", "test-ns", "test-node").unwrap();
        let mut durability = DurabilityImpl::new(actor_id, host_functions);

        // ACT & ASSERT: Without journal storage, persist returns error
        let persist_result = durability
            .persist(test_context("", ""), "test-event".to_string(), vec![])
            .await;
        const NO_STORAGE: &str =
            r#"{"code":"internal","message":"Journal storage not configured"}"#;
        assert_eq!(persist_result.err().as_deref(), Some(NO_STORAGE));

        // checkpoint returns error without storage
        let checkpoint_result = durability.checkpoint(test_context("", "")).await;
        assert_eq!(checkpoint_result.err().as_deref(), Some(NO_STORAGE));

        // is_replaying returns false (default) even without storage
        let is_replaying_result = durability.is_replaying(test_context("", "")).await;
        assert!(is_replaying_result.is_ok(), "is_replaying should succeed");
        assert!(
            !is_replaying_result.unwrap(),
            "is_replaying should return false"
        );
    }

    #[tokio::test]
    async fn test_error_handling() {
        // ARRANGE
        let actor_id = ActorId::new("test-actor", "test-type", "test-ns", "test-node").unwrap();
        let host_functions = create_test_host_functions();
        let mut messaging = MessagingImpl::new(actor_id, host_functions);

        // ACT & ASSERT: Test that errors are properly formatted
        let ask_result = messaging
            .ask("target".to_string(), "msg".to_string(), vec![], 1000)
            .await;

        // actor-error is a JSON string
        assert_eq!(
            ask_result.unwrap_err(),
            r#"{"code":"internal","message":"Message sender not configured for ask"}"#
        );
    }

    #[tokio::test]
    async fn test_messaging_impl_spawn_without_sender() {
        // ARRANGE: Test spawn without message sender configured
        let actor_id = ActorId::new("test-actor", "test-type", "test-ns", "test-node").unwrap();
        let host_functions = create_test_host_functions();
        let mut messaging = MessagingImpl::new(actor_id, host_functions);

        let spawn_options = SpawnOptions {
            actor_id: None,
            labels: vec![],
            mailbox_size: None,
            durable: false,
            supervisor: None,
        };

        // ACT & ASSERT: spawn should return error when message sender not configured
        let spawn_result = messaging
            .spawn("worker@1.0.0".to_string(), vec![], spawn_options)
            .await;
        assert_eq!(
            spawn_result.err().as_deref(),
            Some(
                r#"{"code":"internal","message":"Message sender not configured for spawn_actor"}"#
            )
        );
    }

    #[tokio::test]
    async fn test_messaging_impl_spawn_with_mock_sender() {
        // ARRANGE: Create mock message sender that handles spawn
        use plexspaces_wasm_runtime::{GuestMessageSender, GuestSendError};

        struct MockSpawnSender;

        #[async_trait::async_trait]
        impl GuestMessageSender for MockSpawnSender {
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
                Err("Not implemented".into())
            }

            async fn spawn_actor(
                &self,
                _from: &str,
                _module_ref: &str,
                _role: String,
                _args: Vec<(String, String)>,
                actor_name: Option<String>,
            ) -> Result<String, String> {
                let spawned_id =
                    actor_name.unwrap_or_else(|| format!("spawned-{}", ulid::Ulid::new()));
                Ok(spawned_id)
            }

            async fn stop_actor(
                &self,
                _from: &str,
                actor_id: &str,
                _timeout_ms: u64,
            ) -> Result<(), String> {
                if actor_id.is_empty() {
                    Err("Actor ID cannot be empty".to_string())
                } else {
                    Ok(())
                }
            }

            async fn link_actor(
                &self,
                _from: &str,
                _actor_id: &str,
                _linked_actor_id: &str,
            ) -> Result<(), String> {
                Ok(())
            }

            async fn unlink_actor(
                &self,
                _from: &str,
                _actor_id: &str,
                _linked_actor_id: &str,
            ) -> Result<(), String> {
                Ok(())
            }

            async fn monitor_actor(&self, _from: &str, _actor_id: &str) -> Result<u64, String> {
                Ok(1)
            }

            async fn demonitor_actor(&self, _from: &str, _monitor_ref: u64) -> Result<(), String> {
                Ok(())
            }
        }

        let host_functions = Arc::new(plexspaces_wasm_runtime::HostFunctions::with_message_sender(
            Arc::new(MockSpawnSender),
        ));
        let actor_id = ActorId::new("test-actor", "test-type", "test-ns", "test-node").unwrap();
        let mut messaging = MessagingImpl::new(actor_id, host_functions);

        // ACT: Test spawn with mock sender
        let spawn_options = SpawnOptions {
            actor_id: None,
            labels: vec![],
            mailbox_size: None,
            durable: false,
            supervisor: None,
        };
        let spawn_result = messaging
            .spawn("worker@1.0.0".to_string(), vec![], spawn_options)
            .await;

        // ASSERT: Should succeed and return actor ID
        assert!(
            spawn_result.is_ok(),
            "spawn should succeed with mock sender"
        );
        let spawned_id = spawn_result.unwrap();
        assert!(
            !spawned_id.is_empty(),
            "spawned actor ID should not be empty"
        );
        assert!(
            spawned_id.starts_with("spawned-"),
            "spawned ID should have prefix"
        );
    }

    #[tokio::test]
    async fn test_messaging_impl_stop_without_sender() {
        // ARRANGE: Test stop without message sender configured
        let actor_id = ActorId::new("test-actor", "test-type", "test-ns", "test-node").unwrap();
        let host_functions = create_test_host_functions();
        let mut messaging = MessagingImpl::new(actor_id, host_functions);

        // ACT & ASSERT: stop should return error when message sender not configured
        let stop_result = messaging.stop("target-actor".to_string(), 5000).await;
        assert_eq!(
            stop_result.err().as_deref(),
            Some(r#"{"code":"internal","message":"Message sender not configured for stop_actor"}"#)
        );
    }

    #[tokio::test]
    async fn test_messaging_impl_stop_with_mock_sender() {
        // ARRANGE: Create mock message sender that handles stop
        use plexspaces_wasm_runtime::{GuestMessageSender, GuestSendError};

        struct MockStopSender;

        #[async_trait::async_trait]
        impl GuestMessageSender for MockStopSender {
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
                Err("Not implemented".into())
            }

            async fn spawn_actor(
                &self,
                _from: &str,
                _module_ref: &str,
                _role: String,
                _args: Vec<(String, String)>,
                _actor_id: Option<String>,
            ) -> Result<String, String> {
                Err("Not implemented".into())
            }

            async fn stop_actor(
                &self,
                _from: &str,
                actor_id: &str,
                timeout_ms: u64,
            ) -> Result<(), String> {
                if actor_id.is_empty() {
                    return Err("Actor ID cannot be empty".to_string());
                }
                if timeout_ms == 0 {
                    return Err("Timeout cannot be 0".to_string());
                }
                Ok(())
            }

            async fn link_actor(
                &self,
                _from: &str,
                _actor_id: &str,
                _linked_actor_id: &str,
            ) -> Result<(), String> {
                Ok(())
            }

            async fn unlink_actor(
                &self,
                _from: &str,
                _actor_id: &str,
                _linked_actor_id: &str,
            ) -> Result<(), String> {
                Ok(())
            }

            async fn monitor_actor(&self, _from: &str, _actor_id: &str) -> Result<u64, String> {
                Ok(1)
            }

            async fn demonitor_actor(&self, _from: &str, _monitor_ref: u64) -> Result<(), String> {
                Ok(())
            }
        }

        let host_functions = Arc::new(plexspaces_wasm_runtime::HostFunctions::with_message_sender(
            Arc::new(MockStopSender),
        ));
        let actor_id = ActorId::new("test-actor", "test-type", "test-ns", "test-node").unwrap();
        let mut messaging = MessagingImpl::new(actor_id, host_functions);

        // ACT: Test stop with mock sender
        let stop_result = messaging.stop("target-actor".to_string(), 5000).await;

        // ASSERT: Should succeed
        assert!(stop_result.is_ok(), "stop should succeed with mock sender");
    }
}
