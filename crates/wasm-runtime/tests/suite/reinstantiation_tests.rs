// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Sequential handle() calls on one `WasmInstance` each succeed with their own result, and the
//! component state survives the fresh Store created after every call.
//! The calculator is a checked-in fixture: a failed load, instantiation or call fails the test.

#[cfg(test)]
#[cfg(feature = "component-model")]
mod tests {
    use plexspaces_wasm_runtime::WasmRuntime;

    use crate::suite::calculator_support::calculator::{
        add, assert_sum, instantiate, load_calculator, state,
    };

    /// Test: Call handle_message() twice on the same WasmInstance
    ///
    /// The runtime re-instantiates the component after every handle() call; two sequential
    /// calls through the public API must both succeed with their own sums.
    #[tokio::test]
    async fn test_two_sequential_handle_calls_via_public_api() {
        let runtime = WasmRuntime::new().await.expect("Failed to create runtime");
        let module = load_calculator(&runtime).await;
        let instance = instantiate(&runtime, module, "test-sequential-1", false).await;

        assert_sum(&add(&instance, 10, 20).await, 10, 20);
        assert_sum(&add(&instance, 3, 4).await, 3, 4);
    }

    /// Test: Verify state is preserved across handle() calls
    ///
    /// Re-instantiation restores the saved state, so call 1 is visible after call 2.
    #[tokio::test]
    async fn test_state_preserved_across_handle_calls() {
        let runtime = WasmRuntime::new().await.expect("Failed to create runtime");
        let module = load_calculator(&runtime).await;
        let instance = instantiate(&runtime, module, "test-state-1", false).await;

        assert_sum(&add(&instance, 10, 20).await, 10, 20);
        assert_sum(&add(&instance, 3, 4).await, 3, 4);

        let state = state(&instance).await;
        assert_eq!(state["calculation_count"], 2, "both calls must be counted: {state}");
        assert_eq!(state["last_result"], 7.0, "last result must be add(3, 4): {state}");
    }
}
