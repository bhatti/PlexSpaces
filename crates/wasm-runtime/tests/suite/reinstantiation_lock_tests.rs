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

//! Concurrent messages to one actor (and to several actors) each get their own sum back and
//! never an error reply. Isolation is asserted through those replies, not through timing.

#[cfg(test)]
#[cfg(feature = "component-model")]
mod tests {
    use plexspaces_wasm_runtime::{WasmInstance, WasmRuntime};
    use std::sync::Arc;

    use crate::suite::calculator_support::calculator::{
        add, assert_sum, instantiate, load_calculator,
    };

    /// Pooling is enabled so the concurrent-instantiation limit is actually reachable.
    const POOLING: bool = true;

    /// Runs `add(a, b)` for every pair concurrently on one actor and checks each reply.
    async fn assert_concurrent_adds(instance: &Arc<WasmInstance>, pairs: Vec<(u64, u64)>) {
        let handles: Vec<_> = pairs
            .iter()
            .map(|&(a, b)| {
                let instance = instance.clone();
                tokio::spawn(async move { (a, b, add(&instance, a, b).await) })
            })
            .collect();
        let results = futures::future::join_all(handles).await;
        assert_eq!(results.len(), pairs.len());
        for result in results {
            let (a, b, response) = result.expect("Task panicked");
            assert_sum(&response, a, b);
        }
    }

    /// Test: Concurrent messages to the same actor are serialized by re-instantiation lock
    ///
    /// This test verifies that:
    /// 1. Multiple concurrent messages to the same actor don't cause concurrent re-instantiations
    /// 2. All messages are processed successfully, each with its own sum
    /// 3. No concurrent limit errors occur
    #[tokio::test(flavor = "multi_thread")]
    async fn test_concurrent_messages_same_actor() {
        let runtime = WasmRuntime::new().await.expect("Failed to create runtime");
        let module = load_calculator(&runtime).await;
        let instance = instantiate(&runtime, module, "test-actor-1", POOLING).await;

        let pairs: Vec<(u64, u64)> = (0..20).map(|i| (i, i + 1)).collect();
        assert_concurrent_adds(&instance, pairs).await;
    }

    /// Test: Concurrent messages to different actors can re-instantiate concurrently
    ///
    /// This test verifies that:
    /// 1. Different actors can re-instantiate concurrently (no cross-actor blocking)
    /// 2. Every actor answers every message with the right sum
    #[tokio::test(flavor = "multi_thread")]
    async fn test_concurrent_messages_different_actors() {
        let runtime = WasmRuntime::new().await.expect("Failed to create runtime");
        let module = load_calculator(&runtime).await;

        let mut instances = Vec::new();
        for i in 0..5 {
            let name = format!("test-actor-{i}");
            instances.push(instantiate(&runtime, module.clone(), &name, POOLING).await);
        }

        // Two messages per actor, all actors in flight together; operands differ per actor so a
        // reply routed to the wrong actor would carry the wrong sum.
        let runs: Vec<_> = instances
            .iter()
            .enumerate()
            .map(|(idx, instance)| {
                let base = idx as u64 * 100;
                let pairs = vec![(base, base + 1), (base + 1, base + 2)];
                assert_concurrent_adds(instance, pairs)
            })
            .collect();
        futures::future::join_all(runs).await;
    }

    /// Test: Re-instantiation lock prevents Wasmtime concurrent limit errors
    ///
    /// This test verifies that even with many concurrent messages to the same actor,
    /// we don't hit Wasmtime's concurrent instantiation limit (default: 10 per memory stripe).
    #[tokio::test(flavor = "multi_thread")]
    async fn test_reinstantiation_lock_prevents_concurrent_limit() {
        let runtime = WasmRuntime::new().await.expect("Failed to create runtime");
        let module = load_calculator(&runtime).await;
        let instance = instantiate(&runtime, module, "test-actor-lock", POOLING).await;

        // 50 concurrent calls exceed max_pooled_instances (10); none may answer an error.
        let pairs: Vec<(u64, u64)> = (0..50).map(|i| (i, i + 1)).collect();
        assert_concurrent_adds(&instance, pairs).await;
    }

    /// Test: every response matches its own request despite concurrent arrival
    ///
    /// Operands are unique per message, so a lost, duplicated or swapped reply is a wrong sum.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_each_concurrent_response_matches_its_own_request() {
        let runtime = WasmRuntime::new().await.expect("Failed to create runtime");
        let module = load_calculator(&runtime).await;
        let instance = instantiate(&runtime, module, "test-actor-order", POOLING).await;

        let pairs: Vec<(u64, u64)> = (0..10).map(|i| (i, 1000 + i)).collect();
        assert_concurrent_adds(&instance, pairs).await;
    }
}
