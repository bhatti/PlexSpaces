// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Tests for WASM component re-entrance safety and post-init re-instantiation.
//!
//! An actor keeps one Store for its whole life; the first, sequential, concurrent and post-error
//! calls must never trap with "cannot enter component instance", and state must survive them.
//! The calculator is a checked-in fixture: a failed load, instantiation or call fails the test.

#[cfg(test)]
#[cfg(feature = "component-model")]
mod tests {
    use plexspaces_wasm_runtime::{WasmInstance, WasmRuntime};

    use crate::suite::calculator_support::calculator::{
        add, assert_sum, call, instantiate, load_calculator, state,
    };

    /// Instantiates the calculator as actor `name`.
    async fn create_instance(name: &str) -> std::sync::Arc<WasmInstance> {
        let runtime = WasmRuntime::new().await.expect("Failed to create runtime");
        let module = load_calculator(&runtime).await;
        instantiate(&runtime, module, name).await
    }

    /// Test: Concurrent handle() calls to the same actor don't produce re-entry traps.
    ///
    /// The component_state mutex serializes access, so only one handle() runs at a time.
    /// Every concurrent request must succeed and return its own sum.
    #[tokio::test]
    async fn test_concurrent_handles_no_reentry_trap() {
        let instance = create_instance("test-concurrent-reentry").await;

        let handles: Vec<_> = (0..10u64)
            .map(|i| {
                let instance = instance.clone();
                tokio::spawn(async move { (i, add(&instance, i, i + 1).await) })
            })
            .collect();
        for result in futures::future::join_all(handles).await {
            let (i, response) = result.expect("Task panicked");
            assert_sum(&response, i, i + 1);
        }
    }

    /// Test: State is preserved across handle() calls via get_state/set_state cycle.
    ///
    /// Two calls on one instance are counted together after re-instantiation.
    #[tokio::test]
    async fn test_state_preserved_across_reinstantiations() {
        let instance = create_instance("test-state-preserve").await;

        assert_sum(&add(&instance, 10, 20).await, 10, 20);
        assert_sum(&add(&instance, 1, 2).await, 1, 2);

        let state = state(&instance).await;
        assert_eq!(
            state["calculation_count"], 2,
            "both calls must be counted: {state}"
        );
        assert_eq!(
            state["last_result"], 3.0,
            "last result must be add(1, 2): {state}"
        );
    }

    /// Test: After a handle() error reply, subsequent handle() calls still work.
    ///
    /// An unknown operation makes the actor answer with an error reply; the instance must
    /// stay usable and the failed call must not be counted.
    #[tokio::test]
    async fn test_recovery_after_handle_error() {
        let instance = create_instance("test-error-recovery").await;

        let bad = call(
            &instance,
            "calculate",
            r#"{"operation":"bogus","operands":[1,2]}"#,
        )
        .await;
        assert!(
            bad.contains("\"error\""),
            "unknown operation must answer with an error: {bad}"
        );
        assert!(
            !bad.contains("cannot enter"),
            "error reply must not be a re-entry trap: {bad}"
        );

        assert_sum(&add(&instance, 5, 3).await, 5, 3);

        let state = state(&instance).await;
        assert_eq!(
            state["calculation_count"], 1,
            "only the successful call counts: {state}"
        );
    }
}
