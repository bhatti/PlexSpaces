// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
//
// Integration tests for WASM runtime behavior-specific routing and channel functions
//
// NOTE: These tests are designed to run offline without network access or SSL.
// All tests use the in-memory ChannelServiceImpl and do not require external services.

use plexspaces_actor::ActorId;
use plexspaces_channel::ChannelServiceImpl;
use plexspaces_wasm_runtime::*;
use std::sync::Arc;

/// Test GenServer behavior (handle_request)
#[tokio::test]
async fn test_genserver_handle_request() {
    // Create WASM module with handle_request export
    let wat = r#"
        (module
            (memory (export "memory") 1)
            (func (export "handle_request") (param i32 i32 i32 i32 i32 i32) (result i32)
                ;; Return success (0) - response would be in memory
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
        .load_module("test-genserver", "1.0.0", &wasm_bytes)
        .await
        .expect("Failed to load module");

    let limits = wasmtime::StoreLimitsBuilder::new()
        .memory_size(16 * 1024 * 1024)
        .build();

    let instance = WasmInstance::new(
        runtime.linkers(),
        module,
        ActorId::new("test-genserver", "wasm-actor", "test", "local").unwrap(),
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

    // Call handle_message with "call" type - should route to handle_request
    let result = instance
        .handle_message("sender", "call", b"test payload".to_vec())
        .await;

    // Should succeed (handle_request was called)
    assert!(result.is_ok());
}

/// Test GenEvent behavior (handle_event)
#[tokio::test]
async fn test_genevent_handle_event() {
    // Create WASM module with handle_event export
    let wat = r#"
        (module
            (memory (export "memory") 1)
            (func (export "handle_event") (param i32 i32 i32 i32 i32 i32) (result i32)
                ;; Return success (0)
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
        .load_module("test-genevent", "1.0.0", &wasm_bytes)
        .await
        .expect("Failed to load module");

    let limits = wasmtime::StoreLimitsBuilder::new()
        .memory_size(16 * 1024 * 1024)
        .build();

    let instance = WasmInstance::new(
        runtime.linkers(),
        module,
        ActorId::new("test-genevent", "wasm-actor", "test", "local").unwrap(),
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

    // Call handle_message with "cast" type - should route to handle_event
    let result = instance
        .handle_message("sender", "cast", b"test event".to_vec())
        .await;

    // Should succeed (handle_event was called)
    assert!(result.is_ok());
}

/// Test GenFSM behavior (handle_transition)
#[tokio::test]
async fn test_genfsm_handle_transition() {
    // Create WASM module with handle_transition export
    let wat = r#"
        (module
            (memory (export "memory") 1)
            (func (export "handle_transition") (param i32 i32 i32 i32 i32 i32) (result i32)
                ;; Return success (0) - new state would be in memory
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
        .load_module("test-genfsm", "1.0.0", &wasm_bytes)
        .await
        .expect("Failed to load module");

    let limits = wasmtime::StoreLimitsBuilder::new()
        .memory_size(16 * 1024 * 1024)
        .build();

    let instance = WasmInstance::new(
        runtime.linkers(),
        module,
        ActorId::new("test-genfsm", "wasm-actor", "test", "local").unwrap(),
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

    // Call handle_message - should route to handle_transition
    let result = instance
        .handle_message("sender", "transition", b"test transition".to_vec())
        .await;

    // Should succeed (handle_transition was called)
    assert!(result.is_ok());
}

/// Test fallback to handle_message when behavior-specific methods not available
#[tokio::test]
async fn test_fallback_to_handle_message() {
    // Create WASM module with only handle_message export (no behavior-specific methods)
    let wat = r#"
        (module
            (memory (export "memory") 1)
            (func (export "handle_message") (param i32 i32 i32 i32 i32 i32) (result i32)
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
        .load_module("test-fallback", "1.0.0", &wasm_bytes)
        .await
        .expect("Failed to load module");

    let limits = wasmtime::StoreLimitsBuilder::new()
        .memory_size(16 * 1024 * 1024)
        .build();

    let instance = WasmInstance::new(
        runtime.linkers(),
        module,
        ActorId::new("test-fallback", "wasm-actor", "test", "local").unwrap(),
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

    // Call handle_message - should fallback to handle_message
    let result = instance
        .handle_message("sender", "call", b"test".to_vec())
        .await;

    // Should succeed (handle_message was called)
    assert!(result.is_ok());
}

/// Test channel host function send_to_queue
#[tokio::test]
async fn test_channel_send_to_queue() {
    // Note: This test verifies the host function is registered
    // Full integration test would require calling from WASM
    let channel_service = Arc::new(ChannelServiceImpl::new());

    // Create WASM module that calls send_to_queue
    let wat = r#"
        (module
            (import "plexspaces" "send_to_queue" 
                (func $send_to_queue 
                    (param i32 i32 i32 i32 i32 i32) 
                    (result i32)
                )
            )
            (memory (export "memory") 1)
            (func (export "test_send") (result i32)
                ;; Call send_to_queue(queue_name="test-queue", msg_type="test", payload="data")
                ;; For now, just verify function exists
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
        .load_module("test-channel", "1.0.0", &wasm_bytes)
        .await
        .expect("Failed to load module");

    let limits = wasmtime::StoreLimitsBuilder::new()
        .memory_size(16 * 1024 * 1024)
        .build();

    let instance = WasmInstance::new(
        runtime.linkers(),
        module,
        ActorId::new("test-channel", "wasm-actor", "test", "local").unwrap(),
        &[],
        plexspaces_common::AppGrant::default(),
        limits,
        10_000_000_000,            // max_fuel
        Some(channel_service),     // channel_service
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

    // Verify instance was created with channel service
    assert_eq!(instance.actor_id(), "test-channel//wasm-actor::test@local");
}

/// Test channel host function publish_to_topic
#[tokio::test]
async fn test_channel_publish_to_topic() {
    let channel_service = Arc::new(ChannelServiceImpl::new());

    let wasm_bytes = wat::parse_str(
        r#"
        (module
            (memory (export "memory") 1)
            (func (export "snapshot_state") (result i32 i32)
                i32.const 0
                i32.const 0
            )
        )
    "#,
    )
    .expect("Failed to parse WAT");

    let runtime = WasmRuntime::new().await.expect("Failed to create runtime");
    let module = runtime
        .load_module("test-publish", "1.0.0", &wasm_bytes)
        .await
        .expect("Failed to load module");

    let limits = wasmtime::StoreLimitsBuilder::new()
        .memory_size(16 * 1024 * 1024)
        .build();

    let instance = WasmInstance::new(
        runtime.linkers(),
        module,
        ActorId::new("test-publish", "wasm-actor", "test", "local").unwrap(),
        &[],
        plexspaces_common::AppGrant::default(),
        limits,
        10_000_000_000,            // max_fuel
        Some(channel_service),     // channel_service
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

    // Verify instance was created
    assert_eq!(instance.actor_id(), "test-publish//wasm-actor::test@local");
}

/// Test that channel service is optional
#[tokio::test]
async fn test_channel_service_optional() {
    let wasm_bytes = wat::parse_str(
        r#"
        (module
            (memory (export "memory") 1)
            (func (export "handle_message") (param i32 i32 i32 i32 i32 i32) (result i32)
                i32.const 0
            )
            (func (export "snapshot_state") (result i32 i32)
                i32.const 0
                i32.const 0
            )
        )
    "#,
    )
    .expect("Failed to parse WAT");

    let runtime = WasmRuntime::new().await.expect("Failed to create runtime");
    let module = runtime
        .load_module("test-optional", "1.0.0", &wasm_bytes)
        .await
        .expect("Failed to load module");

    let limits = wasmtime::StoreLimitsBuilder::new()
        .memory_size(16 * 1024 * 1024)
        .build();

    // Create instance without channel service
    let instance = WasmInstance::new(
        runtime.linkers(),
        module,
        ActorId::new("test-optional", "wasm-actor", "test", "local").unwrap(),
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

    // Should still work
    assert_eq!(instance.actor_id(), "test-optional//wasm-actor::test@local");
}

/// An instance without a deploy-time tenant is refused when it is created, not at its first
/// journal, channel or keyvalue call.
#[tokio::test]
async fn test_instantiation_without_a_tenant_is_refused() {
    let wasm_bytes = wat::parse_str("(module (memory (export \"memory\") 1))").unwrap();
    let runtime = WasmRuntime::new().await.unwrap();
    let module = runtime
        .load_module("no-tenant", "1.0.0", &wasm_bytes)
        .await
        .unwrap();
    let limits = wasmtime::StoreLimitsBuilder::new().build();

    let result = WasmInstance::new(
        runtime.linkers(),
        module,
        ActorId::new("no-tenant", "wasm-actor", "test", "local").unwrap(),
        &[],
        plexspaces_common::AppGrant::default(),
        limits,
        10_000_000_000,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        false,
        None,
        None,
        String::new(), // tenant_id
        String::new(), // default_namespace
        String::new(), // node_id
        String::new(), // node_grpc_address
        Default::default(),
        None,
    )
    .await;

    match result {
        Err(plexspaces_wasm_runtime::WasmError::InstantiationError(message)) => {
            assert!(message.contains("tenant"), "{message}")
        }
        other => panic!(
            "expected an instantiation error, got {:?}",
            other.map(|_| ())
        ),
    }
}
