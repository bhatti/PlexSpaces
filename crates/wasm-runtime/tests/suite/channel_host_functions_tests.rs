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

//! Integration tests for channel host functions
//!
//! ## Purpose
//! Tests that WASM actors can call channel host functions:
//! - send_to_queue
//! - publish_to_topic
//! - receive_from_queue (placeholder for now)

use futures::StreamExt;
use plexspaces_actor::{ActorId, ChannelService, RequestContext, RequestContextExt};
use plexspaces_channel::ChannelServiceImpl;
use plexspaces_wasm_runtime::{WasmInstance, WasmRuntime};
use std::sync::Arc;
use std::time::Duration;
use wasmtime::StoreLimitsBuilder;

const TENANT: &str = "tenant-1";
const NAMESPACE: &str = "ns-1";

/// Request context of the tenant/namespace the instances under test are deployed for.
fn actor_ctx() -> RequestContext {
    RequestContext::new_without_auth(TENANT.to_string(), NAMESPACE.to_string())
}

/// Create a WASM module that calls send_to_queue host function
fn create_send_to_queue_module() -> Vec<u8> {
    wat::parse_str(
        r#"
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
                ;; Write queue name "test-queue" at offset 0
                (i32.store8 (i32.const 0) (i32.const 116)) ;; 't'
                (i32.store8 (i32.const 1) (i32.const 101)) ;; 'e'
                (i32.store8 (i32.const 2) (i32.const 115)) ;; 's'
                (i32.store8 (i32.const 3) (i32.const 116)) ;; 't'
                (i32.store8 (i32.const 4) (i32.const 45)) ;; '-'
                (i32.store8 (i32.const 5) (i32.const 113)) ;; 'q'
                (i32.store8 (i32.const 6) (i32.const 117)) ;; 'u'
                (i32.store8 (i32.const 7) (i32.const 101)) ;; 'e'
                (i32.store8 (i32.const 8) (i32.const 117)) ;; 'u'
                (i32.store8 (i32.const 9) (i32.const 101)) ;; 'e'
                
                ;; Write message type "test" at offset 10
                (i32.store8 (i32.const 10) (i32.const 116)) ;; 't'
                (i32.store8 (i32.const 11) (i32.const 101)) ;; 'e'
                (i32.store8 (i32.const 12) (i32.const 115)) ;; 's'
                (i32.store8 (i32.const 13) (i32.const 116)) ;; 't'
                
                ;; Write payload "hello" at offset 14
                (i32.store8 (i32.const 14) (i32.const 104)) ;; 'h'
                (i32.store8 (i32.const 15) (i32.const 101)) ;; 'e'
                (i32.store8 (i32.const 16) (i32.const 108)) ;; 'l'
                (i32.store8 (i32.const 17) (i32.const 108)) ;; 'l'
                (i32.store8 (i32.const 18) (i32.const 111)) ;; 'o'
                
                ;; Call send_to_queue(queue_name_ptr=0, queue_name_len=10, msg_type_ptr=10, msg_type_len=4, payload_ptr=14, payload_len=5)
                (call $send_to_queue
                    (i32.const 0)  ;; queue_name_ptr
                    (i32.const 10) ;; queue_name_len
                    (i32.const 10) ;; msg_type_ptr
                    (i32.const 4)  ;; msg_type_len
                    (i32.const 14) ;; payload_ptr
                    (i32.const 5)  ;; payload_len
                )
                drop
                i32.const 0
            )
            (func (export "snapshot_state") (result i32 i32)
                i32.const 0
                i32.const 0
            )
        )
    "#,
    )
    .expect("Failed to parse WAT")
}

/// Create a WASM module that calls publish_to_topic host function
fn create_publish_to_topic_module() -> Vec<u8> {
    wat::parse_str(
        r#"
        (module
            (import "plexspaces" "publish_to_topic" 
                (func $publish_to_topic 
                    (param i32 i32 i32 i32 i32 i32) 
                    (result i32)
                )
            )
            (memory (export "memory") 1)
            (func (export "init") (param i32 i32) (result i32)
                i32.const 0
            )
            (func (export "handle_message") (param i32 i32 i32 i32 i32 i32) (result i32)
                ;; Write topic name "test-topic" at offset 0
                (i32.store8 (i32.const 0) (i32.const 116)) ;; 't'
                (i32.store8 (i32.const 1) (i32.const 101)) ;; 'e'
                (i32.store8 (i32.const 2) (i32.const 115)) ;; 's'
                (i32.store8 (i32.const 3) (i32.const 116)) ;; 't'
                (i32.store8 (i32.const 4) (i32.const 45)) ;; '-'
                (i32.store8 (i32.const 5) (i32.const 116)) ;; 't'
                (i32.store8 (i32.const 6) (i32.const 111)) ;; 'o'
                (i32.store8 (i32.const 7) (i32.const 112)) ;; 'p'
                (i32.store8 (i32.const 8) (i32.const 105)) ;; 'i'
                (i32.store8 (i32.const 9) (i32.const 99))  ;; 'c'
                
                ;; Write message type "event" at offset 10
                (i32.store8 (i32.const 10) (i32.const 101)) ;; 'e'
                (i32.store8 (i32.const 11) (i32.const 118)) ;; 'v'
                (i32.store8 (i32.const 12) (i32.const 101)) ;; 'e'
                (i32.store8 (i32.const 13) (i32.const 110)) ;; 'n'
                (i32.store8 (i32.const 14) (i32.const 116)) ;; 't'
                
                ;; Write payload "data" at offset 15
                (i32.store8 (i32.const 15) (i32.const 100)) ;; 'd'
                (i32.store8 (i32.const 16) (i32.const 97))  ;; 'a'
                (i32.store8 (i32.const 17) (i32.const 116)) ;; 't'
                (i32.store8 (i32.const 18) (i32.const 97))  ;; 'a'
                
                ;; Call publish_to_topic(topic_name_ptr=0, topic_name_len=10, msg_type_ptr=10, msg_type_len=5, payload_ptr=15, payload_len=4)
                (call $publish_to_topic
                    (i32.const 0)  ;; topic_name_ptr
                    (i32.const 10) ;; topic_name_len
                    (i32.const 10) ;; msg_type_ptr
                    (i32.const 5)  ;; msg_type_len
                    (i32.const 15) ;; payload_ptr
                    (i32.const 4)  ;; payload_len
                )
                drop
                i32.const 0
            )
            (func (export "snapshot_state") (result i32 i32)
                i32.const 0
                i32.const 0
            )
        )
    "#,
    )
    .expect("Failed to parse WAT")
}

#[tokio::test]
async fn test_send_to_queue_host_function() {
    let channel_service = Arc::new(ChannelServiceImpl::new());
    let observer = channel_service.clone();

    let runtime = WasmRuntime::new().await.expect("Failed to create runtime");
    let wasm_bytes = create_send_to_queue_module();
    let module = runtime
        .load_module("queue-actor", "1.0.0", &wasm_bytes)
        .await
        .expect("Failed to load module");

    let limits = StoreLimitsBuilder::new()
        .memory_size(16 * 1024 * 1024)
        .build();

    let instance = WasmInstance::new(
        runtime.linkers(),
        module,
        ActorId::new("queue-actor", "wasm-actor", "test", "local").unwrap(),
        &[],
        plexspaces_common::AppGrant::default(),
        limits,
        10_000_000_000, // max_fuel
        Some(channel_service),
        None,  // message_sender
        None,  // tuplespace_provider
        None,  // keyvalue_store
        None,  // process_group_registry
        None,  // lock_manager
        None,  // object_registry
        None,  // journal_storage
        None,  // blob_service
        None,  // elastic_pool_service
        None,  // outbound_http_client
        false, // durability_enabled
        None,  // global_reinstantiation_semaphore
        None,  // shared_timer_pool
        TENANT.to_string(),
        NAMESPACE.to_string(),
        String::new(),      // node_id,
        String::new(),      // node_grpc_address,
        Default::default(), // outbox_scopes
        None,               // reminder_wake
    )
    .await
    .expect("Failed to create instance");

    // Call handle_message which will call send_to_queue
    instance
        .handle_message("sender", "test", b"trigger".to_vec())
        .await
        .expect("Failed to handle message");

    // The send runs on a spawned task; receive blocks until the message arrives.
    let message = observer
        .receive_from_queue(&actor_ctx(), "test-queue", Some(Duration::from_secs(30)))
        .await
        .expect("receive failed")
        .expect("message was not sent to the actor's tenant scope");
    assert_eq!(message.payload.as_slice(), b"hello");
    assert_eq!(message.message_type.as_str(), "test");
}

#[tokio::test]
async fn test_publish_to_topic_host_function() {
    let channel_service = Arc::new(ChannelServiceImpl::new());
    let observer = channel_service.clone();
    // Subscribe before the actor publishes so the event is delivered to this stream.
    let mut events = observer
        .subscribe_to_topic(&actor_ctx(), "test-topic")
        .await
        .expect("Failed to subscribe");

    let runtime = WasmRuntime::new().await.expect("Failed to create runtime");
    let wasm_bytes = create_publish_to_topic_module();
    let module = runtime
        .load_module("topic-actor", "1.0.0", &wasm_bytes)
        .await
        .expect("Failed to load module");

    let limits = StoreLimitsBuilder::new()
        .memory_size(16 * 1024 * 1024)
        .build();

    let instance = WasmInstance::new(
        runtime.linkers(),
        module,
        ActorId::new("topic-actor", "wasm-actor", "test", "local").unwrap(),
        &[],
        plexspaces_common::AppGrant::default(),
        limits,
        10_000_000_000, // max_fuel
        Some(channel_service),
        None,  // message_sender
        None,  // tuplespace_provider
        None,  // keyvalue_store
        None,  // process_group_registry
        None,  // lock_manager
        None,  // object_registry
        None,  // journal_storage
        None,  // blob_service
        None,  // elastic_pool_service
        None,  // outbound_http_client
        false, // durability_enabled
        None,  // global_reinstantiation_semaphore
        None,  // shared_timer_pool
        TENANT.to_string(),
        NAMESPACE.to_string(),
        String::new(),      // node_id,
        String::new(),      // node_grpc_address,
        Default::default(), // outbox_scopes
        None,               // reminder_wake
    )
    .await
    .expect("Failed to create instance");

    // Call handle_message which will call publish_to_topic
    instance
        .handle_message("sender", "test", b"trigger".to_vec())
        .await
        .expect("Failed to handle message");

    // The publish runs on a spawned task; the subscribed stream yields once it lands.
    let message = tokio::time::timeout(Duration::from_secs(30), events.next())
        .await
        .expect("no event published to the actor's tenant scope")
        .expect("stream ended");
    assert_eq!(message.payload.as_slice(), b"data");
    assert_eq!(message.message_type.as_str(), "event");
}

#[tokio::test]
async fn test_send_to_queue_without_channel_service() {
    let runtime = WasmRuntime::new().await.expect("Failed to create runtime");
    let wasm_bytes = create_send_to_queue_module();
    let module = runtime
        .load_module("queue-actor", "1.0.0", &wasm_bytes)
        .await
        .expect("Failed to load module");

    let limits = StoreLimitsBuilder::new()
        .memory_size(16 * 1024 * 1024)
        .build();

    let instance = WasmInstance::new(
        runtime.linkers(),
        module,
        ActorId::new("queue-actor", "wasm-actor", "test", "local").unwrap(),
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

    // Should still work (host function returns error code but doesn't crash)
    let result = instance
        .handle_message("sender", "test", b"trigger".to_vec())
        .await;

    // Should succeed (host function handles missing service gracefully)
    assert!(result.is_ok());
}
