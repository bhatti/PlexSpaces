// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Integration tests for WASM component deployment and execution
//! Verifies that components can be instantiated with WASI bindings and function calling works
//!
//! NOTE: These tests are designed to run offline without network access or SSL.
//! Tests load WASM files from the local filesystem and use in-memory services.
//! The calculator fixture is checked in; a missing fixture, a failed instantiation or a failed
//! call fails the tests (see `calculator_support`).

use plexspaces_test_utils::wait::HANG_GUARD;
#[cfg(feature = "component-model")]
use plexspaces_wasm_runtime::WasmError;
use plexspaces_wasm_runtime::WasmRuntime;
use tokio::time::timeout;

#[cfg(feature = "component-model")]
use crate::suite::calculator_support::calculator::{
    add, assert_sum, call, instantiate, instantiate_with_state, load_calculator, state,
};

#[tokio::test]
#[cfg(feature = "component-model")]
async fn test_wasm_component_loading() {
    let runtime = WasmRuntime::new().await.expect("Failed to create runtime");
    let module = load_calculator(&runtime).await;

    assert_eq!(module.name, "calculator");
    assert_eq!(module.version, "1.0.0");
}

#[tokio::test]
#[cfg(feature = "component-model")]
async fn test_wasm_component_instantiation() {
    let runtime = WasmRuntime::new().await.expect("Failed to create runtime");
    let module = load_calculator(&runtime).await;

    let instance = instantiate(&runtime, module, "test-calculator-actor").await;

    assert!(
        instance.actor_id().contains("test-calculator-actor"),
        "instance must carry its actor id, got: {}",
        instance.actor_id()
    );
}

#[tokio::test]
async fn test_traditional_module_still_works() {
    let runtime = timeout(HANG_GUARD, WasmRuntime::new())
        .await
        .expect("WasmRuntime::new() hung")
        .expect("Failed to create runtime");

    // Minimal valid traditional (non-component) module: magic number and version 1.
    let wasm_bytes = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];

    let module = timeout(
        HANG_GUARD,
        runtime.load_module("test-module", "1.0.0", &wasm_bytes),
    )
    .await
    .expect("Module loading hung")
    .unwrap_or_else(|e| panic!("Traditional WASM modules should load successfully: {e}"));

    assert_eq!(module.name, "test-module");
}

/// Test component init function calling
#[tokio::test]
#[cfg(feature = "component-model")]
async fn test_component_init_function() {
    let runtime = WasmRuntime::new().await.expect("Failed to create runtime");
    let module = load_calculator(&runtime).await;

    // Instantiation runs init(); the instance is only returned if init succeeded. The
    // calculator rejects a non-JSON initial state, so a JSON object is supplied.
    let instance = instantiate_with_state(
        &runtime,
        module,
        "test-calculator-init",
        br#"{"application_id":"test-app"}"#,
    )
    .await;

    assert!(instance.actor_id().contains("test-calculator-init"));
    assert_sum(&add(&instance, 1, 2).await, 1, 2);
}

/// Test component handle_message function calling
#[tokio::test]
#[cfg(feature = "component-model")]
async fn test_component_handle_message() {
    let runtime = WasmRuntime::new().await.expect("Failed to create runtime");
    let module = load_calculator(&runtime).await;
    let instance = instantiate(&runtime, module, "test-calculator-handle").await;

    // The calculator answers a non-JSON payload with an error reply, not a trap.
    let reply: serde_json::Value =
        serde_json::from_str(&call(&instance, "call", "test-message").await)
            .expect("the calculator answers JSON");

    let error = reply["error"]
        .as_str()
        .expect("a non-JSON payload must answer an error");
    assert!(
        error.starts_with("invalid payload"),
        "unexpected error reply: {reply}"
    );
}

/// Test component error handling
#[tokio::test]
#[cfg(feature = "component-model")]
async fn test_component_error_handling() {
    let runtime = timeout(HANG_GUARD, WasmRuntime::new())
        .await
        .expect("WasmRuntime::new() hung")
        .expect("Failed to create runtime");

    for (name, bytes) in [("invalid", vec![0x00, 0x01, 0x02, 0x03]), ("empty", vec![])] {
        let result = timeout(HANG_GUARD, runtime.load_module(name, "1.0.0", &bytes))
            .await
            .expect("Module loading hung");

        assert!(
            matches!(result, Err(WasmError::CompilationError(_))),
            "{name} WASM should fail with CompilationError, got: {:?}",
            result.map(|m| m.name)
        );
    }
}

/// Test component with empty initial state
#[tokio::test]
#[cfg(feature = "component-model")]
async fn test_component_empty_initial_state() {
    let runtime = WasmRuntime::new().await.expect("Failed to create runtime");
    let module = load_calculator(&runtime).await;

    let instance = instantiate(&runtime, module, "test-empty-state").await;

    assert_sum(&add(&instance, 2, 2).await, 2, 2);
}

/// Test that handling a message is reflected in the actor's state
#[tokio::test]
#[cfg(feature = "component-model")]
async fn test_component_observability() {
    let runtime = WasmRuntime::new().await.expect("Failed to create runtime");
    let module = load_calculator(&runtime).await;
    let instance = instantiate(&runtime, module, "test-observability").await;

    assert_sum(&add(&instance, 4, 5).await, 4, 5);

    let state = state(&instance).await;
    assert_eq!(
        state["calculation_count"], 1,
        "one call must be counted: {state}"
    );
    assert_eq!(
        state["last_result"], 9.0,
        "last result must be add(4, 5): {state}"
    );
}

/// Test component with different message types
#[tokio::test]
#[cfg(feature = "component-model")]
async fn test_component_different_message_types() {
    let runtime = WasmRuntime::new().await.expect("Failed to create runtime");
    let module = load_calculator(&runtime).await;
    let instance = instantiate(&runtime, module, "test-message-types").await;

    // With an empty payload "call"/"cast" carry no `op`; any other type is taken as the op name.
    for msg_type in ["call", "cast", "info", "custom-type"] {
        let reply: serde_json::Value = serde_json::from_str(&call(&instance, msg_type, "").await)
            .expect("the calculator answers JSON");
        let error = reply["error"]
            .as_str()
            .unwrap_or_else(|| panic!("'{msg_type}': {reply}"));
        if msg_type == "call" || msg_type == "cast" {
            assert_eq!(error, "missing op", "'{msg_type}'");
        } else {
            assert!(
                error.contains(msg_type),
                "'{msg_type}' must name itself: {reply}"
            );
        }
    }
}
