// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
//
// Comprehensive coverage tests for WASM runtime
// Tests edge cases, error paths, and all code branches

use async_trait::async_trait;
use futures::stream::BoxStream;
use plexspaces_actor::{ActorId, ChannelService, RequestContext, RequestContextExt};
use plexspaces_channel::ChannelServiceImpl;
use plexspaces_proto::common::v1::Message;
use plexspaces_wasm_runtime::{WasmInstance, WasmRuntime};
use std::sync::Arc;
use std::time::Duration;
use wasmtime::StoreLimitsBuilder;

/// ChannelService that delegates to the real, tenant-scoped `ChannelServiceImpl` and can
/// simulate failures.
struct ErrorProneChannelService {
    inner: ChannelServiceImpl,
    should_fail_send: bool,
    should_fail_receive: bool,
}

impl ErrorProneChannelService {
    fn new() -> Self {
        Self {
            inner: ChannelServiceImpl::new(),
            should_fail_send: false,
            should_fail_receive: false,
        }
    }

    fn with_send_error(mut self) -> Self {
        self.should_fail_send = true;
        self
    }

    fn with_receive_error(mut self) -> Self {
        self.should_fail_receive = true;
        self
    }

    /// Queues `message` in the scope the hosts under test are deployed for.
    async fn seed_actor_scope(&self, queue: &str, message: Message) {
        self.inner
            .send_to_queue(&actor_scope_ctx(), queue, message)
            .await
            .expect("seed message");
    }
}

const TENANT: &str = "tenant-1";
const NAMESPACE: &str = "ns-1";

/// Request context of the tenant and namespace the hosts under test are deployed for.
fn actor_scope_ctx() -> RequestContext {
    RequestContext::new_without_auth(TENANT.to_string(), NAMESPACE.to_string())
}

fn simulated(message: &str) -> plexspaces_common::channel_service::ChannelServiceError {
    plexspaces_common::channel_service::ChannelServiceError::new(
        plexspaces_proto::channel::v1::ChannelErrorCode::ChannelErrorInternal,
        message,
    )
}

#[async_trait]
impl ChannelService for ErrorProneChannelService {
    async fn send_to_queue(
        &self,
        ctx: &RequestContext,
        queue_name: &str,
        message: Message,
    ) -> Result<String, plexspaces_common::channel_service::ChannelServiceError> {
        if self.should_fail_send {
            return Err(simulated("Simulated send error"));
        }
        self.inner.send_to_queue(ctx, queue_name, message).await
    }

    async fn publish_to_topic(
        &self,
        ctx: &RequestContext,
        topic_name: &str,
        message: Message,
    ) -> Result<String, plexspaces_common::channel_service::ChannelServiceError> {
        self.inner.publish_to_topic(ctx, topic_name, message).await
    }

    async fn subscribe_to_topic(
        &self,
        ctx: &RequestContext,
        topic_name: &str,
    ) -> Result<BoxStream<'static, Message>, plexspaces_common::channel_service::ChannelServiceError>
    {
        self.inner.subscribe_to_topic(ctx, topic_name).await
    }

    async fn receive_from_queue(
        &self,
        ctx: &RequestContext,
        queue_name: &str,
        timeout: Option<Duration>,
    ) -> Result<Option<Message>, plexspaces_common::channel_service::ChannelServiceError> {
        if self.should_fail_receive {
            return Err(simulated("Simulated receive error"));
        }
        self.inner
            .receive_from_queue(ctx, queue_name, timeout)
            .await
    }

    async fn shutdown(&self) {
        self.inner.shutdown().await;
    }
}

/// Test HostFunctions::new()
#[tokio::test]
async fn test_host_functions_new() {
    use plexspaces_wasm_runtime::HostFunctions;
    let _host_functions = HostFunctions::new();
    // Should create without error
    assert!(true); // Just verify it doesn't panic
}

/// Test HostFunctions::default()
#[tokio::test]
async fn test_host_functions_default() {
    use plexspaces_wasm_runtime::HostFunctions;
    let _host_functions = HostFunctions::default();
    // Should create without error
    assert!(true);
}

/// Test HostFunctions::with_channel_service()
#[tokio::test]
async fn test_host_functions_with_channel_service() {
    use plexspaces_wasm_runtime::HostFunctions;
    let channel_service = Arc::new(ErrorProneChannelService::new());
    let host_functions = HostFunctions::with_channel_service(channel_service)
        .with_tenant(TENANT.to_string(), NAMESPACE.to_string());

    // Test send_to_queue with channel service
    let result = host_functions
        .send_to_queue("test-queue", "test", b"payload".to_vec())
        .await;
    assert!(result.is_ok());
}

/// Test HostFunctions::send_to_queue() without channel service
#[tokio::test]
async fn test_host_functions_send_to_queue_no_service() {
    use plexspaces_wasm_runtime::HostFunctions;
    let host_functions = HostFunctions::new();

    let result = host_functions
        .send_to_queue("test-queue", "test", b"payload".to_vec())
        .await;
    assert_eq!(
        result.unwrap_err().message,
        "Channel service not configured"
    );
}

/// Test HostFunctions::publish_to_topic() without channel service
#[tokio::test]
async fn test_host_functions_publish_to_topic_no_service() {
    use plexspaces_wasm_runtime::HostFunctions;
    let host_functions = HostFunctions::new();

    let result = host_functions
        .publish_to_topic("test-topic", "test", b"payload".to_vec())
        .await;
    assert_eq!(
        result.unwrap_err().message,
        "Channel service not configured"
    );
}

/// Test HostFunctions::receive_from_queue() without channel service
#[tokio::test]
async fn test_host_functions_receive_from_queue_no_service() {
    use plexspaces_wasm_runtime::HostFunctions;
    let host_functions = HostFunctions::new();

    let result = host_functions.receive_from_queue("test-queue", 1000).await;
    assert_eq!(
        result.unwrap_err().message,
        "Channel service not configured"
    );
}

/// Test HostFunctions::receive_from_queue() with timeout
#[tokio::test(start_paused = true)]
async fn test_host_functions_receive_from_queue_with_timeout() {
    use plexspaces_wasm_runtime::HostFunctions;
    let channel_service = Arc::new(ErrorProneChannelService::new());
    let host_functions = HostFunctions::with_channel_service(channel_service)
        .with_tenant(TENANT.to_string(), NAMESPACE.to_string());

    // Test with timeout (should return None if no message)
    let result = host_functions.receive_from_queue("test-queue", 100).await;
    assert!(result.is_ok());
    assert!(result.unwrap().is_none());
}

/// Test HostFunctions::receive_from_queue() with message
#[tokio::test]
async fn test_host_functions_receive_from_queue_with_message() {
    use plexspaces_wasm_runtime::HostFunctions;
    let channel_service = Arc::new(ErrorProneChannelService::new());

    // Add a message to the queue
    channel_service
        .seed_actor_scope(
            "test-queue",
            Message {
                id: "test-msg-001".to_string(),
                payload: b"test".to_vec(),
                message_type: "test".to_string(),
                ..Default::default()
            },
        )
        .await;

    let host_functions = HostFunctions::with_channel_service(channel_service)
        .with_tenant(TENANT.to_string(), NAMESPACE.to_string());

    // Test receiving message
    let result = host_functions.receive_from_queue("test-queue", 0).await;
    assert!(result.is_ok());
    let (msg_type, payload) = result.unwrap().unwrap();
    assert_eq!(payload, b"test");
    assert!(!msg_type.is_empty());
}

/// Test HostFunctions::receive_from_queue() error handling
#[tokio::test]
async fn test_host_functions_receive_from_queue_error() {
    use plexspaces_wasm_runtime::HostFunctions;
    let channel_service = Arc::new(ErrorProneChannelService::new().with_receive_error());
    let host_functions = HostFunctions::with_channel_service(channel_service)
        .with_tenant(TENANT.to_string(), NAMESPACE.to_string());

    let result = host_functions.receive_from_queue("test-queue", 0).await;
    assert_eq!(result.unwrap_err().message, "Simulated receive error");
}

/// `WasmRuntime::instantiate` honors `WasmConfig::durability_enabled` instead of forcing it off.
#[tokio::test]
async fn test_instantiate_honors_durability_config() {
    use plexspaces_wasm_runtime::WasmConfig;

    let wat = r#"
        (module
            (memory (export "memory") 1)
            (func (export "init") (param i32 i32) (result i32) i32.const 0)
        )
    "#;
    let wasm_bytes = wat::parse_str(wat).expect("Failed to parse WAT");
    let runtime = WasmRuntime::new().await.expect("Failed to create runtime");
    let module = runtime
        .load_module("durable-actor", "1.0.0", &wasm_bytes)
        .await
        .expect("Failed to load module");
    let actor_id = ActorId::new("durable-actor", "wasm-actor", "test", "local").unwrap();

    for durability_enabled in [true, false] {
        let config = WasmConfig {
            durability_enabled,
            tenant_id: TENANT.to_string(),
            ..Default::default()
        };
        let instance = runtime
            .instantiate(
                module.clone(),
                actor_id.clone(),
                &[],
                config,
                None, // channel_service
                None, // message_sender
                None, // tuplespace_provider
                None, // keyvalue_store
                None, // process_group_registry
                None, // lock_manager
                None, // object_registry
                None, // journal_storage
                None, // blob_service
                None, // elastic_pool_service
                None, // outbound_http_client
            )
            .await
            .expect("Failed to instantiate");
        assert_eq!(instance.durability_enabled(), durability_enabled);
    }
}

/// Test behavior routing with error in handle_request
#[tokio::test]
async fn test_handle_request_error() {
    let wat = r#"
        (module
            (memory (export "memory") 1)
            (func (export "init") (param i32 i32) (result i32)
                i32.const 0
            )
            (func (export "handle_request") (param i32 i32 i32 i32 i32 i32) (result i32)
                ;; Return error code (non-zero)
                i32.const -1
            )
            (func (export "snapshot_state") (result i32 i32)
                i32.const 0
                i32.const 0
            )
        )
    "#;

    let wasm_bytes = wat::parse_str(wat).expect("Failed to parse WAT");
    let runtime = WasmRuntime::new().await.expect("Failed to create runtime");
    let module = runtime
        .load_module("error-actor", "1.0.0", &wasm_bytes)
        .await
        .expect("Failed to load module");

    let limits = StoreLimitsBuilder::new()
        .memory_size(16 * 1024 * 1024)
        .build();

    let instance = WasmInstance::new(
        runtime.linkers(),
        module,
        ActorId::new("error-actor", "wasm-actor", "test", "local").unwrap(),
        &[],
        plexspaces_common::AppGrant::default(),
        limits,
        10_000_000_000,            // max_fuel
        None,                      // channel_service
        None,                      // message_sender
        None,                      // tuplespace_provider
        None,                      // keyvalue_store
        None,                      // process_group_registry
        None,                      // lock_manager
        None,                      // object_registry
        None,                      // journal_storage
        None,                      // blob_service
        None,                      // elastic_pool_service
        None,                      // outbound_http_client
        false,                     // durability_enabled
        None,                      // global_reinstantiation_semaphore
        None,                      // shared_timer_pool
        "test-tenant".to_string(), // tenant_id
        String::new(),             // default_namespace
        String::new(),             // node_id,
        String::new(),             // node_grpc_address,
        Default::default(),        // outbox_scopes
        None,                      // reminder_wake
    )
    .await
    .expect("Failed to create instance");

    // Call with "call" - should route to handle_request which returns error
    let result = instance
        .handle_message("sender", "call", b"test".to_vec())
        .await;

    // Should succeed (error code is handled internally)
    assert!(result.is_ok());
}

/// Test behavior routing with error in handle_event
#[tokio::test]
async fn test_handle_event_error() {
    let wat = r#"
        (module
            (memory (export "memory") 1)
            (func (export "init") (param i32 i32) (result i32)
                i32.const 0
            )
            (func (export "handle_event") (param i32 i32 i32 i32 i32 i32) (result i32)
                ;; Return error code (non-zero)
                i32.const -1
            )
            (func (export "snapshot_state") (result i32 i32)
                i32.const 0
                i32.const 0
            )
        )
    "#;

    let wasm_bytes = wat::parse_str(wat).expect("Failed to parse WAT");
    let runtime = WasmRuntime::new().await.expect("Failed to create runtime");
    let module = runtime
        .load_module("error-actor", "1.0.0", &wasm_bytes)
        .await
        .expect("Failed to load module");

    let limits = StoreLimitsBuilder::new()
        .memory_size(16 * 1024 * 1024)
        .build();

    let instance = WasmInstance::new(
        runtime.linkers(),
        module,
        ActorId::new("error-actor", "wasm-actor", "test", "local").unwrap(),
        &[],
        plexspaces_common::AppGrant::default(),
        limits,
        10_000_000_000,            // max_fuel
        None,                      // channel_service
        None,                      // message_sender
        None,                      // tuplespace_provider
        None,                      // keyvalue_store
        None,                      // process_group_registry
        None,                      // lock_manager
        None,                      // object_registry
        None,                      // journal_storage
        None,                      // blob_service
        None,                      // elastic_pool_service
        None,                      // outbound_http_client
        false,                     // durability_enabled
        None,                      // global_reinstantiation_semaphore
        None,                      // shared_timer_pool
        "test-tenant".to_string(), // tenant_id
        String::new(),             // default_namespace
        String::new(),             // node_id,
        String::new(),             // node_grpc_address,
        Default::default(),        // outbox_scopes
        None,                      // reminder_wake
    )
    .await
    .expect("Failed to create instance");

    // Call with "cast" - should route to handle_event which returns error code
    let result = instance
        .handle_message("sender", "cast", b"test".to_vec())
        .await;

    // Should succeed (error code is handled internally, same as handle_request)
    assert!(result.is_ok());
}

/// Test channel host function error handling
#[tokio::test]
async fn test_channel_host_function_error_handling() {
    let channel_service = Arc::new(ErrorProneChannelService::new().with_send_error());

    let wat = r#"
        (module
            (import "plexspaces" "send_to_queue" 
                (func $send_to_queue 
                    (param i32 i32 i32 i32 i32 i32) 
                    (result i32)
                )
            )
            (memory (export "memory") 1)
            (func (export "init") (param i32 i32) (result i32)
                i32.const 0
            )
            (func (export "handle_message") (param i32 i32 i32 i32 i32 i32) (result i32)
                ;; Write queue name "test" at offset 0
                (i32.store8 (i32.const 0) (i32.const 116)) ;; 't'
                (i32.store8 (i32.const 1) (i32.const 101)) ;; 'e'
                (i32.store8 (i32.const 2) (i32.const 115)) ;; 's'
                (i32.store8 (i32.const 3) (i32.const 116)) ;; 't'
                
                ;; Call send_to_queue (will fail)
                (call $send_to_queue
                    (i32.const 0)  ;; queue_name_ptr
                    (i32.const 4)  ;; queue_name_len
                    (i32.const 0)  ;; msg_type_ptr
                    (i32.const 0)  ;; msg_type_len
                    (i32.const 0)  ;; payload_ptr
                    (i32.const 0)  ;; payload_len
                )
                drop
                i32.const 0
            )
            (func (export "snapshot_state") (result i32 i32)
                i32.const 0
                i32.const 0
            )
        )
    "#;

    let wasm_bytes = wat::parse_str(wat).expect("Failed to parse WAT");
    let runtime = WasmRuntime::new().await.expect("Failed to create runtime");
    let module = runtime
        .load_module("error-actor", "1.0.0", &wasm_bytes)
        .await
        .expect("Failed to load module");

    let limits = StoreLimitsBuilder::new()
        .memory_size(16 * 1024 * 1024)
        .build();

    let instance = WasmInstance::new(
        runtime.linkers(),
        module,
        ActorId::new("error-actor", "wasm-actor", "test", "local").unwrap(),
        &[],
        plexspaces_common::AppGrant::default(),
        limits,
        10_000_000_000, // max_fuel
        Some(channel_service),
        None,                      // message_sender
        None,                      // tuplespace_provider
        None,                      // keyvalue_store
        None,                      // process_group_registry
        None,                      // lock_manager
        None,                      // object_registry
        None,                      // journal_storage
        None,                      // blob_service
        None,                      // elastic_pool_service
        None,                      // outbound_http_client
        false,                     // durability_enabled
        None,                      // global_reinstantiation_semaphore
        None,                      // shared_timer_pool
        "test-tenant".to_string(), // tenant_id
        String::new(),             // default_namespace
        String::new(),             // node_id,
        String::new(),             // node_grpc_address,
        Default::default(),        // outbox_scopes
        None,                      // reminder_wake
    )
    .await
    .expect("Failed to create instance");

    // Should handle error gracefully (host function logs error but doesn't crash)
    let result = instance
        .handle_message("sender", "test", b"trigger".to_vec())
        .await;

    // Should succeed (error is logged but doesn't propagate)
    assert!(result.is_ok());
}

/// Test with_services() method
#[tokio::test]
async fn test_host_functions_with_services() {
    use plexspaces_wasm_runtime::HostFunctions;
    let channel_service = Arc::new(ErrorProneChannelService::new());
    let host_functions = HostFunctions::with_services(None, Some(channel_service))
        .with_tenant(TENANT.to_string(), NAMESPACE.to_string());

    // Test that channel service works
    let result = host_functions
        .send_to_queue("test-queue", "test", b"payload".to_vec())
        .await;
    assert!(result.is_ok());
}

/// Test message type extraction from Message
#[tokio::test]
async fn test_message_type_extraction() {
    use plexspaces_wasm_runtime::HostFunctions;
    let channel_service = Arc::new(ErrorProneChannelService::new());

    // Add a message with specific type
    channel_service
        .seed_actor_scope(
            "test-queue",
            Message {
                id: "test-msg-002".to_string(),
                payload: b"test".to_vec(),
                message_type: "custom-type".to_string(),
                ..Default::default()
            },
        )
        .await;

    let host_functions = HostFunctions::with_channel_service(channel_service)
        .with_tenant(TENANT.to_string(), NAMESPACE.to_string());

    let result = host_functions.receive_from_queue("test-queue", 0).await;
    assert!(result.is_ok());
    let (msg_type, _) = result.unwrap().unwrap();
    assert_eq!(msg_type, "custom-type");
}
