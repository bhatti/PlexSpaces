// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Comprehensive integration tests for all WASM host functions
//! Validates that all core abstractions are available via WASM

#[cfg(feature = "component-model")]
mod tests {
    use plexspaces_actor::ActorId;
    use plexspaces_wasm_runtime::component_host::plexspaces::actor::{
        durability::Host as DurabilityHost,
        logging::Host as LoggingHost,
        messaging::Host as MessagingHost,
        tuplespace::Host as TuplespaceHost,
        types::{Context, SpawnOptions},
    };
    use plexspaces_wasm_runtime::component_host::{
        DurabilityImpl, LoggingImpl, MessagingImpl, TuplespaceImpl,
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

    fn create_test_host_functions_with_channel_service() -> Arc<HostFunctions> {
        let channel_service = Arc::new(plexspaces_channel::ChannelServiceImpl::new());
        Arc::new(
            HostFunctions::with_channel_service(channel_service)
                .with_tenant("tenant-1".to_string(), "ns-1".to_string()),
        )
    }

    /// Test that all messaging functions are accessible
    #[tokio::test(start_paused = true)]
    async fn test_messaging_functions_accessible() {
        use MessagingHost;
        let actor_id = ActorId::new("test-actor", "test-type", "test-ns", "test-node").unwrap();
        let host_functions = create_test_host_functions();
        let mut messaging = MessagingImpl::new(actor_id.clone(), host_functions.clone());

        // Test all messaging functions
        let self_id = messaging.self_id().await;
        assert_eq!(self_id, actor_id.to_string());

        let now = messaging.now().await;
        assert!(now > 0);

        let parent_id: Option<String> = messaging.parent_id().await;
        assert!(parent_id.is_none()); // No parent in test

        // Test tell (should work even without message sender)
        let _ = messaging
            .tell("target".to_string(), "msg".to_string(), vec![])
            .await;

        // Test ask (should return error without message sender, but function exists)
        use plexspaces_wasm_runtime::component_host::plexspaces::actor::types::ActorError;
        let ask_result: Result<Vec<u8>, ActorError> = messaging
            .ask("target".to_string(), "msg".to_string(), vec![], 1000)
            .await;
        assert_eq!(
            ask_result.unwrap_err(),
            r#"{"code":"internal","message":"Message sender not configured for ask"}"#
        );

        // Test reply (will fail without pending ask, which is expected behavior)
        let reply_result: Result<(), ActorError> =
            messaging.reply("corr-123".to_string(), vec![]).await;
        assert_eq!(
            reply_result.unwrap_err(),
            r#"{"code":"internal","message":"No pending ask found for correlation_id: corr-123"}"#
        );

        // Test spawn (should return error without message sender)
        let spawn_options = SpawnOptions {
            actor_id: None,
            labels: vec![],
            mailbox_size: None,
            durable: false,
            supervisor: None,
        };
        let spawn_result: Result<String, ActorError> = messaging
            .spawn("module@1.0.0".to_string(), vec![], spawn_options)
            .await;
        assert_eq!(
            spawn_result.unwrap_err(),
            r#"{"code":"internal","message":"Message sender not configured for spawn_actor"}"#
        );

        // Test stop (should return error without message sender)
        let stop_result = messaging.stop("target".to_string(), 5000).await;
        assert_eq!(
            stop_result.unwrap_err(),
            r#"{"code":"internal","message":"Message sender not configured for stop_actor"}"#
        );

        // Test link/unlink/monitor/demonitor (all return error without message sender)
        assert_eq!(
            messaging.link("target".to_string()).await.unwrap_err(),
            r#"{"code":"internal","message":"Failed to link actor: Message sender not configured for link_actor"}"#
        );
        assert_eq!(
            messaging.unlink("target".to_string()).await.unwrap_err(),
            r#"{"code":"internal","message":"Failed to unlink actor: Message sender not configured for unlink_actor"}"#
        );
        assert_eq!(
            messaging.monitor("target".to_string()).await.unwrap_err(),
            r#"{"code":"internal","message":"Failed to monitor actor: Message sender not configured for monitor_actor"}"#
        );
        assert_eq!(
            messaging.demonitor(0).await.unwrap_err(),
            r#"{"code":"internal","message":"Failed to demonitor actor: Message sender not configured for demonitor_actor"}"#
        );

        // Test send_after/cancel_timer
        let timer_id = messaging
            .send_after(100, "msg".to_string(), vec![])
            .await
            .unwrap();
        assert!(messaging.cancel_timer(timer_id).await.is_ok());

        // Test sleep (virtual time: the test runs with `start_paused`, so nothing waits)
        let start = tokio::time::Instant::now();
        messaging.sleep(50).await;
        let duration = start.elapsed();
        assert!(duration.as_millis() >= 50);
    }

    /// Test that all channel functions are accessible
    #[tokio::test]
    async fn test_channel_functions_accessible() {
        let host_functions = create_test_host_functions_with_channel_service();

        // Test send_to_queue via HostFunctions
        let _ = host_functions.send_to_queue("queue", "msg", vec![]).await;

        // Test receive_from_queue via HostFunctions
        let _ = host_functions.receive_from_queue("queue", 0).await;

        // Test publish_to_topic via HostFunctions
        let _ = host_functions
            .publish_to_topic("topic", "msg", vec![])
            .await;
    }

    /// Test that all tuplespace functions are accessible
    #[tokio::test]
    async fn test_tuplespace_functions_accessible() {
        use TuplespaceHost;
        let actor_id = ActorId::new("test-actor", "test-type", "test-ns", "test-node").unwrap();
        let mut tuplespace = TuplespaceImpl::new(None, actor_id);

        // All tuplespace functions should be accessible
        // They may return errors if TupleSpaceProvider is not configured, but functions exist
        let _ = tuplespace.write(test_context("", ""), vec![]).await;
        let _ = tuplespace.read(test_context("", ""), vec![]).await;
        let _ = tuplespace.take(test_context("", ""), vec![]).await;
        let _ = tuplespace.count(test_context("", ""), vec![]).await;
        let _ = tuplespace.read_all(test_context("", ""), vec![], 10).await;
        let _ = tuplespace
            .write_with_ttl(test_context("", ""), vec![], 1000)
            .await;
        let _ = tuplespace
            .read_blocking(test_context("", ""), vec![], 100)
            .await;
        let _ = tuplespace
            .take_blocking(test_context("", ""), vec![], 100)
            .await;
    }

    /// Test that all durability functions are accessible
    #[tokio::test]
    async fn test_durability_functions_accessible() {
        use DurabilityHost;
        let actor_id = ActorId::new("test-actor", "test-type", "test-ns", "test-node").unwrap();
        let host_functions = create_test_host_functions();
        let mut durability = DurabilityImpl::new(actor_id, host_functions);

        // All durability functions should be accessible
        let _ = durability
            .persist(test_context("", ""), "event".to_string(), vec![])
            .await;
        let _ = durability.persist_batch(test_context("", ""), vec![]).await;
        let _ = durability.checkpoint(test_context("", "")).await;
        let _ = durability.get_sequence(test_context("", "")).await;
        let _ = durability
            .get_checkpoint_sequence(test_context("", ""))
            .await;
        let is_replaying = durability.is_replaying(test_context("", "")).await.unwrap();
        assert_eq!(is_replaying, false); // Not replaying in test
        let _ = durability
            .cache_side_effect(test_context("", ""), "key".to_string(), vec![])
            .await;
        let _ = durability
            .read_journal(test_context("", ""), 0, 0, 100)
            .await;
        let _ = durability.compact(test_context("", ""), 0).await;
    }

    /// Test that all logging functions are accessible
    #[tokio::test]
    async fn test_logging_functions_accessible() {
        use LoggingHost;
        let actor_id = ActorId::new("test-actor", "test-type", "test-ns", "test-node").unwrap();
        let mut logging = LoggingImpl { actor_id };

        // All logging functions should be accessible
        logging.trace("trace".to_string()).await;
        logging.debug("debug".to_string()).await;
        logging.info("info".to_string()).await;
        logging.warn("warn".to_string()).await;
        logging.error("error".to_string()).await;

        let span_id = logging.start_span("span".to_string()).await;
        logging.end_span(span_id).await;
        logging.add_span_event("event".to_string(), vec![]).await;
    }
}
